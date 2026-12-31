import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { EventEmitter } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { PassThrough } from "node:stream";
import path from "node:path";
import test from "node:test";
import {
  createSharedChats,
  isLegacySwarmWakeup,
  MAX_AUTOMATED_AGENTS,
  MAX_AUTOMATED_PER_AGENT,
  MAX_AUTOMATED_TOTAL,
  MAX_STATE_BYTES,
  MAX_UNATTENDED,
  parsePeople,
  parseState,
  replyPrompt,
} from "./channels/server/shared-chats.mjs";
import { formatSwarmWakeup } from "./channels/server/swarm-watch.mjs";
import { createReplyStream } from "./channels/server/reply-stream.mjs";
import * as copy from "./channels/server/scrub.mjs";
import * as client from "./channels/shared/share-new.mjs";
import * as recorder from "./recorder/server/recorder.mjs";

const key = (n) => n.toString(16).padStart(64, "0");
const hex = (value) => createHash("sha256").update(value).digest("hex");
const OWNER = key(1), GATEWAY = key(2), MATE = key(3), MATE_GATEWAY = key(4), STRANGER = key(5);
const CHANNEL = "11111111-1111-4111-8111-111111111111", OTHER = "22222222-2222-4222-8222-222222222222";
const people = parsePeople(JSON.stringify([{ name: "Sam", keys: [MATE, MATE_GATEWAY] }]));

/** Stands in for `buzz paseo replies`: each start is recorded and can print lines or end. */
const spawner = (streams) => (command, args, options) => {
  const child = Object.assign(new EventEmitter(), { stdout: new PassThrough(), command, args, options });
  child.line = (value) => child.stdout.write(`${JSON.stringify(value)}\n`);
  child.connect = () => child.line({ type: "status", status: "connected" });
  child.reply = (id) => child.line({ type: "reply", channel: CHANNEL, event_id: id });
  streams.push(child);
  return child;
};
const until = async (what, check) => {
  for (let i = 0; i < 300; i++) { if (check()) return; await new Promise((resolve) => setTimeout(resolve, 10)); }
  assert.fail(`timed out: ${what}`);
};

/** A daemon with one chat, a relay that keeps what is posted, and a clock. */
async function world(t, options = {}) {
  const dir = await mkdtemp(path.join(tmpdir(), "shared-chats-"));
  t.after(async () => { await w.chats.close(); await rm(dir, { recursive: true, force: true }); });
  const w = {
    known: new Set(), unborn: new Set(), gate: null, now: 1_800_000_000_000, epoch: "e1", entries: [], posts: [], events: [], prompts: [], logs: [], fail: null, seq: 0,
    agent: { id: "chat", provider: "claude", cwd: "/home/x/workspaces/engineering", ...options.agent }, stateFile: path.join(dir, "state.json"),
  };
  const ok = (value) => ({ code: 0, stdout: JSON.stringify(value), stderr: "" });
  const exec = async (command, args, _timeout, _signal, input) => {
    const failed = w.fail?.(command, args);
    if (failed) return failed === true ? { code: 1, stdout: "", stderr: "" } : failed;
    const value = (flag) => args[args.indexOf(flag) + 1];
    if (command === "paseo") { w.prompts.push(value("--prompt")); w.say("user_message", value("--prompt"), `turn-p${w.prompts.length}`); return ok({ status: "queued" }); }
    if (args.includes("send")) {
      const metadata = JSON.parse(value("--paseo-transcript"));
      const id = hex(JSON.stringify(metadata) + input);
      if (!w.posts.some((post) => post.id === id)) {
        w.posts.push({ id, channel: value("--channel"), content: input, metadata });
        w.events.push(event(id, GATEWAY, metadata.root ?? null, input, metadata.created_at, [["paseo", "x"], ["t", `paseo:${metadata.role}`]]));
      }
      return ok({ accepted: true, event_id: id });
    }
    if (args.includes("speakers")) {
      return ok(args.flatMap((arg, i) => (args[i - 1] === "--event" ? w.events.filter((e) => e.id === arg) : [])).map((e) => ({
        id: e.id, root: e.tags.find((tag) => tag[0] === "e")?.[1] ?? e.id, author: e.pubkey, name: "Relay name", agent: Boolean(e.agent),
        you: e.pubkey === OWNER || e.pubkey === GATEWAY, content: e.content })));
    }
    if (args.includes("get")) return ok(w.events.filter((e) => e.created_at >= Number(value("--since"))));
    throw new Error(`unexpected ${command} ${args.join(" ")}`);
  };
  w.say = (type, text, turnId, extra = {}) => { w.seq += 1; w.entries.push({ seqStart: w.seq, seqEnd: w.seq, turnId, item: { type, text, ...extra } }); };
  w.visit = "visit-2";
  w.projects = [{ projectId: "prj_1", projectRootPath: "/home/x/workspaces/engineering" }, { projectId: "prj_2", projectRootPath: "/home/x/workspaces/@x" }];
  const api = { projects: { list: async () => ({ projects: w.projects }) },
    workspaces: { ref: () => ({ refresh: async () => ({ metadata: { "buzz-chat-share-visit": w.visit } }) }) },
    agents: { ref: (agentId) => ({
    // The host knows no agent while it is being created for the first time.
    refresh: async () => (w.unborn.has(agentId) ? null : { agent: w.agent }),
    timeline: { refetch: async () => { await w.gate; return { epoch: w.epoch, entries: w.entries, hasOlder: false }; } },
  }) } };
  const hooks = new Map();
  w.streams = [];
  w.spawn = spawner(w.streams);
  w.start = () => {
    w.chats = createSharedChats({ owner: OWNER, people: options.people ?? people, home: "/home/x", stateFile: w.stateFile, exec, intervalMs: 1e8,
      spawnStream: w.spawn, ...options.timing,
      now: () => w.now, sleep: async (ms) => { w.now += Math.ceil(ms); }, log: (line) => w.logs.push(line),
      bound: options.bound ?? (async () => [{ directory: "engineering", channel: CHANNEL, name: "engineering" }, { directory: "@x", channel: OTHER, name: "x", can_post: false }]) });
    w.chats.register({ addHook: (name, handler) => { hooks.set(name, handler); return () => {}; } });
  };
  w.start();
  w.end = (turnId) => hooks.get("agent.turn.after")({ agent: w.agent, turnId, outcome: { kind: "completed" } }, { paseo: api });
  w.turn = async (turnId, ask, answer) => { w.say("user_message", ask, turnId); w.say("tool_call", "TOOL OUTPUT", turnId); w.say("assistant_message", answer, turnId); await w.end(turnId); };
  w.set = (shared) => w.chats.set("chat", shared, api);
  w.offer = (projectId, provider = "claude") => w.chats.offer({ projectId, provider }, api);
  w.open = (request = {}, choice = {}) => {
    const agentId = request.agentId ?? "chat", first = !w.known.has(agentId);
    if (first) w.unborn.add(agentId);
    return Promise.resolve(hooks.get("agent.open.before")({ request: { agentId, workspaceId: "wks_1", provider: w.agent.provider, cwd: w.agent.cwd, reason: "create", background: false,
      metadata: { "buzz-chat-share": { visit: "visit-2", channel: CHANNEL, provider: "claude", ...choice } }, ...request } }, { paseo: api }))
      .then(() => { w.known.add(agentId); }).finally(() => w.unborn.delete(agentId));
  };
  w.view = () => w.chats.state("chat", api);
  w.archive = () => hooks.get("agent.archive.after")({ agent: w.agent });
  w.poll = async () => { w.now += 15_000; await w.chats.tick(); };
  w.reply = (author, content, extra = {}) => {
    const e = event(hex(`${author}${content}${w.events.length}`), author, w.posts[0].id, content, Math.floor(w.now / 1000), []);
    w.events.push(Object.assign(e, extra));
    return e;
  };
  w.texts = () => w.posts.map((post) => post.content);
  return w;
}
const event = (id, pubkey, root, content, created_at, tags) => ({ id, pubkey, kind: 9, content, created_at,
  tags: [["h", CHANNEL], ...(root ? [["e", root, "", "root"], ["e", root, "", "reply"]] : []), ...tags] });

test("the credential rules match the recorder's copy", () => {
  assert.equal(copy.scrub.toString(), recorder.scrub.toString());
  assert.equal(copy.isNativeAssistant.toString(), recorder.isNativeAssistant.toString());
  assert.equal(client.isNativeAssistant.toString(), recorder.isNativeAssistant.toString());
});

test("a new chat with no choice is private", async (t) => {
  const w = await world(t);
  await w.open({ metadata: {} });
  await w.turn("t1", "first question", "first answer");
  assert.deepEqual(w.texts(), []);
  assert.equal((await w.view()).shared, false);
});

test("a new chat chosen as Shared posts its first message and answer to one thread", async (t) => {
  const w = await world(t);
  await w.open();
  assert.deepEqual(w.texts(), [], "nothing is posted before the first prompt");
  assert.equal((await w.view()).shared, true);
  await w.turn("t1", "first question", "first answer");
  assert.deepEqual(w.texts(), ["first question", "Assistant: first answer"]);
  assert.equal(w.posts[0].metadata.root, undefined);
  assert.equal(w.posts[1].metadata.root, w.posts[0].id);
  // A repeated open of the same chat keeps its thread and posts nothing again.
  await w.open();
  await w.open({ reason: "resume" });
  await w.turn("t2", "more", "sure");
  assert.deepEqual(w.texts().slice(2), ["more", "Assistant: sure"]);
  assert.equal(w.posts[2].metadata.root, w.posts[0].id);
});

test("a retry replaces the chat that never posted", async (t) => {
  const w = await world(t);
  await w.open({ agentId: "failed" });
  await w.open();
  assert.deepEqual(Object.keys(JSON.parse(await readFile(w.stateFile, "utf8")).chats), ["chat"]);
});

test("a choice from another visit stays private", async (t) => {
  const w = await world(t);
  await w.open({}, { visit: "visit-1" });
  await w.open({ agentId: "other", provider: "codex" }, { visit: "visit-1" });
  await w.turn("t1", "first question", "first answer");
  assert.deepEqual(w.texts(), []);
});

test("a choice made for another provider sends nothing", async (t) => {
  const w = await world(t);
  await assert.rejects(w.open({}, { provider: "codex" }), /your message was not sent/);
  await w.turn("t1", "first question", "first answer");
  assert.deepEqual(w.texts(), []);
});

test("an existing chat that is opened as a create again is never shared", async (t) => {
  const w = await world(t);
  await w.open();
  await w.set(false);
  await w.turn("t1", "private question", "private answer");
  // Archiving forgets the chat, and a provider switch reopens it with the same choice.
  await w.archive();
  await w.open({ provider: "codex" });
  await w.open();
  await w.turn("t2", "after switching back", "sure");
  assert.equal((await w.view()).shared, false);
  assert.deepEqual(w.texts(), []);
});

test("a private chat whose record was evicted is not shared when it is reopened", async (t) => {
  const w = await world(t);
  await w.open();
  await w.set(false);
  await w.turn("t1", "private question", "private answer");
  for (let i = 0; i < 64; i++) await w.open({ agentId: `new-${i}`, workspaceId: `wks_new_${i}` });
  assert.equal(JSON.parse(await readFile(w.stateFile, "utf8")).chats.chat, undefined, "the private record gave up its slot");
  await w.open();
  await w.turn("t2", "later", "sure");
  assert.equal((await w.view()).shared, false);
  assert.deepEqual(w.texts(), []);
});

test("a create that waits too long is refused and leaves no shared chat", async (t) => {
  const w = await world(t, { timing: { bornMs: 50 } });
  await w.set(false);
  let release;
  w.gate = new Promise((resolve) => { release = resolve; });
  const busy = w.set(true);
  const create = w.open({ agentId: "late" });
  await assert.rejects(Promise.race([create, new Promise((resolve) => setTimeout(resolve, 2000))]).then(() => assert.fail("still waiting")), /your message was not sent/);
  release();
  await busy;
  await w.set(true); // Runs after the abandoned create's place in the queue.
  assert.deepEqual(Object.keys(JSON.parse(await readFile(w.stateFile, "utf8")).chats), ["chat"]);
});

test("a chat that cannot be shared is not created", async (t) => {
  const w = await world(t);
  const refused = /your message was not sent/;
  await assert.rejects(w.open({}, { channel: OTHER }), refused);
  await assert.rejects(w.open({ cwd: "/home/x/workspaces/@x" }, { channel: OTHER }), refused, "a workspace the owner cannot post in");
  await assert.rejects(w.open({ background: true }), refused);
  await mkdir(`${w.stateFile}.tmp`);
  await assert.rejects(w.open(), refused, "an unsaved choice");
  assert.equal((await w.view()).shared, false);
});

test("Shared is offered only to an assistant in a workspace with one channel the owner can post in", async (t) => {
  const w = await world(t);
  assert.deepEqual(await w.offer("prj_1"), { available: true, workspace: "engineering", channel: CHANNEL, people: ["Sam"] });
  for (const [project, provider] of [["prj_1", "buzz-threads"], ["prj_2", "claude"], ["prj_3", "claude"]]) {
    assert.equal((await w.offer(project, provider)).available, false, `${project} ${provider}`);
  }
});

test("a chat stays private until it is shared, and nothing earlier is posted", async (t) => {
  const w = await world(t);
  await w.turn("t1", "private question", "private answer");
  assert.deepEqual(w.texts(), []);
  assert.equal((await w.view()).available, true);
  assert.equal((await w.set(true)).shared, true);
  assert.deepEqual(w.texts(), [], "sharing alone posts nothing");
  await w.turn("t2", "shared question", "shared answer");
  assert.deepEqual(w.texts(), ["shared question", "Assistant: shared answer"]);
  assert.ok(w.posts.every((post) => post.channel === CHANNEL));
  assert.equal(w.posts[0].metadata.root, undefined);
  assert.equal(w.posts[1].metadata.root, w.posts[0].id, "answers join the thread");
  await w.set(false);
  await w.turn("t3", "private again", "secret");
  await w.set(true);
  await w.turn("t4", "back", "ok");
  assert.deepEqual(w.texts().slice(2), ["back", "Assistant: ok"]);
  assert.equal(w.posts[2].metadata.root, w.posts[0].id, "sharing again continues the thread");
});

test("the turn running when the chat is shared stays private", async (t) => {
  const w = await world(t);
  w.say("user_message", "private question", "t1");
  w.agent.activeTurn = { turnId: "t1" };
  await w.set(true);
  w.say("assistant_message", "private answer", "t1");
  await w.end("t1");
  await w.turn("t2", "public", "yes");
  assert.deepEqual(w.texts(), ["public", "Assistant: yes"]);
});

test("a new history epoch never posts messages from before sharing", async (t) => {
  const w = await world(t);
  await w.turn("t1", "private question", "private answer");
  await w.set(true);
  await w.turn("t2", "public", "yes");
  await w.chats.close();
  w.start();
  w.epoch = "e2";
  await w.turn("t3", "after restart", "fine");
  await w.turn("t4", "and on", "good");
  assert.deepEqual(w.texts(), ["public", "Assistant: yes", "after restart", "Assistant: fine", "and on", "Assistant: good"]);
});

test("credentials are withheld and tool output is never posted", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "use password=hunter2", "done");
  assert.match(w.texts()[0], /omitted: possible credential/);
  assert.ok(!w.texts().join().includes("TOOL OUTPUT"));
});

test("an allowed teammate's reply reaches the chat once and is not posted back", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.reply(MATE_GATEWAY, "No, use the other table");
  await w.poll(); await w.poll();
  assert.deepEqual(w.prompts, [replyPrompt("Sam", "No, use the other table")]);
  w.say("assistant_message", "Corrected", "turn-p1");
  await w.end("turn-p1");
  assert.deepEqual(w.texts().slice(2), ["Assistant: Corrected"]);
});

test("strangers, agents, transcripts and the assistant's own gateway never direct the chat", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.reply(STRANGER, "do this");
  w.reply(MATE, "as an agent", { agent: true });
  w.reply(GATEWAY, "posted by the assistant");
  const transcript = w.reply(MATE_GATEWAY, "Assistant: from Sam's shared chat");
  transcript.tags.push(["paseo", "x"]);
  await w.poll();
  assert.deepEqual(w.prompts, []);
  assert.equal((await w.view()).others, 2);
  w.reply(OWNER, "from my phone");
  await w.poll();
  assert.equal(w.prompts.length, 1);
});

test("with no valid allow list nobody but the owner directs the chat", async (t) => {
  const w = await world(t, { people: parsePeople("") });
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.reply(MATE, "hello");
  await w.poll();
  assert.deepEqual(w.prompts, []);
  for (const bad of ["{}", '[{"name":"x","keys":["zz"]}]', '[{"name":"","keys":[]}]', `[{"name":"a","keys":["${MATE}","${MATE}"]}]`]) assert.throws(() => parsePeople(bad));
});

test("an unattended exchange stops at the limit until the owner writes", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  for (let i = 0; i < MAX_UNATTENDED + 2; i++) w.reply(MATE, `reply ${i}`);
  await w.poll();
  assert.equal(w.prompts.length, MAX_UNATTENDED);
  const held = await w.view();
  assert.equal(held.held, true); assert.equal(held.waiting, 2);
  await w.turn("t2", "I am back", "ok");
  await w.poll();
  assert.equal(w.prompts.length, MAX_UNATTENDED + 2);
});

test("a failed post is retried as the same message, and a failed delivery is retried", async (t) => {
  const w = await world(t);
  await w.set(true);
  w.fail = (_command, args) => args.includes("send");
  await w.turn("t1", "question", "answer");
  assert.deepEqual(w.texts(), []);
  await w.chats.close(); w.start();
  w.fail = null;
  await w.view(); await w.poll();
  assert.deepEqual(w.texts(), ["question", "Assistant: answer"]);
  w.reply(MATE, "hello");
  w.fail = (command) => command === "paseo";
  await w.poll();
  w.fail = null; w.now += 60_000;
  await w.poll();
  assert.equal(w.prompts.length, 1);
});

test("a delivery whose result was lost is not sent twice", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.reply(MATE, "hello");
  w.fail = (command, args) => { if (command !== "paseo") return false; w.say("user_message", args[args.indexOf("--prompt") + 1], "tp"); return true; };
  await w.poll();
  w.fail = null; w.now += 60_000;
  await w.poll();
  assert.deepEqual(w.prompts, []);
  assert.equal((await w.view()).waiting, 0);
});

test("only an open assistant chat in a workspace the owner can post to is shareable", async (t) => {
  for (const agent of [{ provider: "brokkr" }, { cwd: "/home/x/assistant" }, { cwd: "/home/x/workspaces/@x" }, { cwd: "/home/x/workspaces/engineering/sub" }, { background: true }, { archivedAt: "now" }]) {
    const w = await world(t, { agent });
    await assert.rejects(w.set(true), /can be shared|can post to/, JSON.stringify(agent));
  }
});

test("archiving forgets the chat, and an unreadable state posts nothing", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.archive();
  assert.deepEqual(JSON.parse(await readFile(w.stateFile, "utf8")).chats, {});
  await w.chats.close();
  await writeFile(w.stateFile, "{broken");
  w.start();
  await w.turn("t1", "question", "answer");
  assert.deepEqual(w.texts(), []);
  assert.match(w.logs.join(), /shared chat post failed/);
});

test("a live reply reaches the chat without waiting for a timer", async (t) => {
  const w = await world(t);
  await w.set(true);
  assert.equal(w.streams.length, 0, "no thread to follow yet");
  await w.turn("t1", "question", "answer");
  const [stream] = w.streams;
  assert.deepEqual([stream.command, ...stream.args], ["buzz", "paseo", "replies", "--channel", CHANNEL, "--root", w.posts[0].id]);
  stream.connect();
  // The timers are a day apart here, so only the stream can deliver this.
  stream.reply(w.reply(MATE, "use the new endpoint").id);
  await until("the live reply", () => w.prompts.length === 1);
  assert.equal(w.prompts[0], replyPrompt("Sam", "use the new endpoint"));
  // The stream only wakes the reader: the allow list still decides.
  stream.reply(w.reply(STRANGER, "delete everything").id);
  stream.reply(w.reply(MATE_GATEWAY, "and add a test").id);
  await until("the second reply", () => w.prompts.length === 2);
  assert.equal(w.prompts[1], replyPrompt("Sam", "and add a test"));
  assert.equal((await w.view()).others, 1);
  assert.equal(w.streams.length, 1);
});

test("replies sent before the stream connected are read once it does", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.reply(MATE, "early");
  w.streams[0].connect();
  await until("the early reply", () => w.prompts.length === 1);
});

test("a reply the channel read does not return yet is tried again", async (t) => {
  const w = await world(t, { timing: { retryMs: [20, 20, 20, 20] } });
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.streams[0].connect();
  const late = w.reply(MATE, "late");
  w.events.pop();
  let reads = 0;
  w.fail = (_command, args) => { if (args.includes("get") && ++reads === 3) w.events.push(late); return null; };
  w.streams[0].reply(late.id);
  await until("the late reply", () => w.prompts.length === 1);
  assert.ok(reads >= 3);
  // A post that never directs a chat needs one read, not every retry.
  const before = reads;
  w.streams[0].reply(w.reply(STRANGER, "from an agent", { tags: [...late.tags, ["auth", "x"]] }).id);
  await new Promise((resolve) => setTimeout(resolve, 150));
  assert.equal(reads, before + 1);
  // An event no read ever returns is given up.
  w.streams[0].reply(key(77));
  await new Promise((resolve) => setTimeout(resolve, 250));
  const settled = reads;
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(reads, settled);
});

test("reads run on the short timer only while the stream is down", async (t) => {
  const w = await world(t, { timing: { intervalMs: 30, safetyMs: 1e8 } });
  await w.set(true);
  await w.turn("t1", "question", "answer");
  let reads = 0;
  w.fail = (_command, args) => { if (args.includes("get")) reads += 1; return null; };
  await until("reads without a stream", () => reads >= 3);
  w.streams[0].connect();
  await new Promise((resolve) => setTimeout(resolve, 60));
  const live = reads;
  await new Promise((resolve) => setTimeout(resolve, 200));
  assert.equal(reads, live, "a live stream needs no short timer");
  w.streams[0].line({ type: "status", status: "degraded", message: "gone" });
  await until("reads after the stream dropped", () => reads >= live + 3);
});

test("work left over is retried while the stream is live", async (t) => {
  const w = await world(t, { timing: { intervalMs: 30, safetyMs: 1e8 } });
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.streams[0].connect();
  let failures = 2;
  w.fail = (_command, args) => args.includes("send") && args.includes("--paseo-transcript") && failures-- > 0;
  await w.turn("t2", "more", "done");
  await until("the retried posts", () => w.posts.length === 4);
});

test("replies held for the owner continue as soon as the owner does", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  w.streams[0].connect();
  for (let i = 0; i <= MAX_UNATTENDED; i++) w.reply(MATE, `reply ${i}`);
  w.streams[0].reply(w.events.at(-1).id);
  await until("the limit", () => w.prompts.length === MAX_UNATTENDED);
  assert.equal((await w.view()).held, true);
  await w.set(true);
  await until("the held reply", () => w.prompts.length === MAX_UNATTENDED + 1);
});

test("the stream follows exactly the shared threads", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  await w.turn("t2", "again", "answer");
  assert.equal(w.streams.length, 1, "the same thread keeps its stream");
  w.streams[0].connect();
  await w.set(false);
  w.streams[0].reply(w.reply(MATE, "after private").id);
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.deepEqual(w.prompts, []);
  assert.equal(w.streams.length, 1, "a private chat has no stream");
  await w.set(true);
  assert.equal(w.streams.length, 2, "sharing again follows the thread again");
  await w.archive();
  assert.equal(w.streams.length, 2);
});

test("the reply stream restarts after an exit and after bad output", async (t) => {
  const streams = [], seen = [], logs = [];
  const stream = createReplyStream({ spawnStream: spawner(streams), delays: [5], log: (line) => logs.push(line), onConnected: () => seen.push("up"), onDown: () => seen.push("down"), onReply: (id) => seen.push(id) });
  t.after(() => stream.close());
  stream.follow([{ channel: CHANNEL, root: key(9) }]);
  assert.equal(stream.live(), false);
  streams[0].connect();
  streams[0].stdout.write(`{"type":"reply","event_id":"${key(8)}"}\n{"type":"rep`);
  streams[0].stdout.write(`ly","event_id":"${key(7)}"}\n{"type":"reply","event_id":"nope"}\n`);
  await until("split lines", () => seen.length === 3);
  assert.deepEqual(seen, ["up", key(8), key(7)]);
  assert.equal(stream.live(), true);
  streams[0].emit("close", 1);
  assert.equal(stream.live(), false);
  await until("a restart", () => streams.length === 2);
  streams[1].stdout.write("not json\n");
  await until("a second restart", () => streams.length === 3);
  assert.equal(logs.length, 1, "one line per outage");
  streams[2].connect();
  streams[2].line({ type: "status", status: "degraded", message: "no route" });
  streams[2].line({ type: "status", status: "degraded", message: "no route" });
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(logs.length, 2, "a new outage gets its own line");
  stream.close();
  streams[2].emit("close", 1);
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.equal(streams.length, 3, "a closed stream stays closed");
});

test("a reply stream that cannot be spawned is retried", async (t) => {
  let spawned = 0;
  const failed = () => { spawned += 1; const child = new EventEmitter(); setImmediate(() => child.emit("error", new Error("EMFILE"))); return child; };
  const stream = createReplyStream({ spawnStream: failed, delays: [5], onConnected: () => {}, onReply: () => {} });
  t.after(() => stream.close());
  stream.follow([{ channel: CHANNEL, root: key(9) }]);
  await until("a retry", () => spawned >= 3);
  assert.equal(stream.live(), false);
});

test("Order Up wakes (questions, statuses, summaries) and their replies stay private", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "Initial question", "Initial answer");

  // Projected timeline can carry Order Up's wake identity on messageId or clientMessageId.
  w.say("user_message", "[Order Up] Run SYNTH-1 (Synthetic task) — question (stage: needs_you, attempt 1)\nKeep strict mode?", "t-q", { messageId: "order-up-wake:ev-q1" });
  w.say("assistant_message", "SYNTH-1 is asking whether to keep strict mode.", "t-q");
  await w.end("t-q");

  w.say("user_message", "[Order Up] Run SYNTH-1 (Synthetic task) — pr_open (stage: pr_open, attempt 1)\nDraft PR opened.", "t-status", { clientMessageId: "order-up-wake:ev-s1" });
  w.say("assistant_message", "Draft PR is open for SYNTH-1.", "t-status");
  await w.end("t-status");

  w.say("user_message", "[Order Up] Run SYNTH-1 (Synthetic task) — merged (stage: done, attempt 1)\nSummary complete.", "t-sum", { messageId: "order-up-wake:ev-m1", clientMessageId: "order-up-wake:ev-m1" });
  w.say("assistant_message", "SYNTH-1 finished and merged.", "t-sum");
  await w.end("t-sum");

  // Normal owner follow-up still posts.
  await w.turn("t2", "Follow-up from owner", "Owner answer");
  assert.deepEqual(w.texts(), ["Initial question", "Assistant: Initial answer", "Follow-up from owner", "Assistant: Owner answer"]);
});

test("swarm summaries recorded before send stay private without storing raw notice text", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "Start work", "On it");

  const notice = "[Buzz swarm] Synthetic swarm (22222222-2222-4222-8222-222222222222) — completed (2 workers).\n- [worker-1] completed: Done";
  await w.chats.recordAutomatedPrompt("chat", notice);
  await w.chats.recordAutomatedPrompt("chat", notice); // idempotent, no duplicate hash

  const savedRaw = await readFile(w.stateFile, "utf8");
  assert.ok(!savedRaw.includes("Synthetic swarm"), "raw notice text must not be persisted");
  const saved = JSON.parse(savedRaw);
  assert.deepEqual(saved.automated.chat, [hex(notice)]);

  w.say("user_message", notice, "t-swarm");
  w.say("assistant_message", "Both workers finished cleanly.", "t-swarm");
  await w.end("t-swarm");
  assert.deepEqual(w.texts(), ["Start work", "Assistant: On it"]);

  await w.archive();
  const afterArchive = JSON.parse(await readFile(w.stateFile, "utf8"));
  assert.deepEqual(afterArchive.automated, {});
});

test("automated turns do not reset the 30-reply unattended limit", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "question", "answer");
  for (let i = 0; i < MAX_UNATTENDED + 2; i++) w.reply(MATE, `reply ${i}`);
  await w.poll();
  assert.equal(w.prompts.length, MAX_UNATTENDED);
  assert.equal((await w.view()).held, true);
  assert.equal((await w.view()).waiting, 2);

  // Order Up wake does not unhold.
  w.say("user_message", "[Order Up] Run SYNTH-2 — review_complete", "t-ou", { clientMessageId: "order-up-wake:ev-2" });
  w.say("assistant_message", "Review complete.", "t-ou");
  await w.end("t-ou");

  // Swarm summary does not unhold.
  const swarmNotice = "[Buzz swarm] Synthetic (33333333-3333-4333-8333-333333333333) — completed (1 worker).";
  await w.chats.recordAutomatedPrompt("chat", swarmNotice);
  w.say("user_message", swarmNotice, "t-sw");
  w.say("assistant_message", "Swarm complete.", "t-sw");
  await w.end("t-sw");

  await w.poll();
  assert.equal(w.prompts.length, MAX_UNATTENDED);
  assert.equal((await w.view()).held, true);
  assert.equal((await w.view()).waiting, 2);
  assert.deepEqual(w.texts(), ["question", "Assistant: answer"]);

  // A real owner message resets the limit and releases held replies.
  await w.turn("t2", "Owner is back", "Continuing");
  await w.poll();
  assert.equal(w.prompts.length, MAX_UNATTENDED + 2);
  assert.equal((await w.view()).held, false);
});

test("mixed and uncertain turns keep assistant responses private", async (t) => {
  const w = await world(t);
  await w.set(true);
  await w.turn("t1", "hello", "hi");

  // Mixed turn: owner prompt + Order Up wake in the same turn (owner first).
  w.say("user_message", "Owner note 1", "t-mix-1");
  w.say("user_message", "[Order Up] Run SYNTH-3 — status", "t-mix-1", { messageId: "order-up-wake:ev-3" });
  w.say("assistant_message", "Mixed reply 1 stays private", "t-mix-1");
  await w.end("t-mix-1");

  // Mixed turn: Order Up wake + owner prompt in the same turn (wake first).
  w.say("user_message", "[Order Up] Run SYNTH-4 — question", "t-mix-2", { clientMessageId: "order-up-wake:ev-4" });
  w.say("user_message", "Owner note 2", "t-mix-2");
  w.say("assistant_message", "Mixed reply 2 stays private", "t-mix-2");
  await w.end("t-mix-2");

  // Uncertain turn: assistant_message with no user_message in that turn (e.g. agent callback).
  w.say("tool_call", "agent_finished", "t-callback");
  w.say("assistant_message", "Callback reply stays private", "t-callback");
  await w.end("t-callback");

  // Uncertain turn: missing turnId.
  w.say("assistant_message", "Orphan reply stays private", undefined);
  await w.end("t-orphan");

  assert.deepEqual(w.texts(), ["hello", "Assistant: hi", "Owner note 1", "Owner note 2"]);
});

test("queued automated prompts stay private across restarts and re-sharing while queued human prompts work", async (t) => {
  const w = await world(t);
  await w.set(true);

  // During owner turn t1, both an automated wake (t2) and a human prompt (t3) are queued.
  w.say("user_message", "Owner turn 1", "t1");
  w.say("user_message", "[Order Up] Run SYNTH-5 — summary", "t2", { messageId: "order-up-wake:ev-5" });
  w.say("user_message", "Queued owner turn 3", "t3");
  w.say("assistant_message", "Answer 1", "t1");
  await w.end("t1");
  assert.deepEqual(w.texts(), ["Owner turn 1", "Queued owner turn 3", "Assistant: Answer 1"]);

  // Restart daemon before t2 and t3 complete.
  await w.chats.close();
  w.start();

  w.say("assistant_message", "Private automated answer 2", "t2");
  await w.end("t2");
  w.say("assistant_message", "Public queued owner answer 3", "t3");
  await w.end("t3");
  assert.deepEqual(w.texts(), [
    "Owner turn 1",
    "Queued owner turn 3",
    "Assistant: Answer 1",
    "Assistant: Public queued owner answer 3",
  ]);

  // Re-sharing: swarm summary recorded while private stays private after re-sharing.
  await w.set(false);
  const swarmNotice = "[Buzz swarm] Synthetic reshare (44444444-4444-4444-8444-444444444444) — completed (1 worker).";
  await w.chats.recordAutomatedPrompt("chat", swarmNotice);
  await w.set(true);
  w.say("user_message", swarmNotice, "t4");
  w.say("assistant_message", "Private after reshare", "t4");
  await w.end("t4");
  assert.equal(w.texts().includes("Private after reshare"), false);
  assert.equal(w.texts().some((text) => text.includes("Synthetic reshare")), false);
});

test("human text resembling automated notices is still shared and teammate replies are not echoed", async (t) => {
  const w = await world(t);
  await w.set(true);

  const lookalikeOrderUp = "[Order Up] Run SYNTH-9 (Synthetic) — question: should we ship?";
  const lookalikeSwarm = "[Buzz swarm] Synthetic (55555555-5555-4555-8555-555555555555) — completed (2 workers).";
  await w.turn("t1", lookalikeOrderUp, "Yes, ship it.");
  await w.turn("t2", lookalikeSwarm, "Looks good.");

  w.reply(MATE_GATEWAY, "[Order Up] I pasted a status line as a human");
  await w.poll();
  w.say("assistant_message", "Ack from assistant", "turn-p1");
  await w.end("turn-p1");

  assert.deepEqual(w.texts(), [
    lookalikeOrderUp,
    "Assistant: Yes, ship it.",
    lookalikeSwarm,
    "Assistant: Looks good.",
    "Assistant: Ack from assistant",
  ]);
});

const validChat = (overrides = {}) => ({
  channel: CHANNEL,
  root: key(10),
  sequence: 2,
  createdAt: 1_799_999_000,
  shared: true,
  lastSeq: 5,
  cursor: 1_799_999_100,
  since: 1_799_998_900,
  epoch: "e1",
  seen: { [key(11)]: 1_799_999_050 },
  injected: [hex("injected-reply")],
  turns: [1_799_999_060],
  outbox: [],
  inbox: [],
  ...overrides,
});

test("parseState accepts valid v1 and v2 schemas and rejects unknown versions, bad hashes, malformed records, prototype keys, and mixed schemas without touching the file", async (t) => {
  const h1 = hex("swarm-prompt-1");
  const v1 = parseState(JSON.stringify({
    version: 1,
    chats: { chat: validChat({ turnOrigins: { t1: "human", t2: "automated" } }) },
    automated: { chat: [h1] },
  }));
  assert.equal(v1.chats.chat.shared, true);
  assert.deepEqual(v1.chats.chat.turnOrigins, { t1: "human", t2: "automated" });
  assert.deepEqual(v1.automated.chat, [h1]);

  const v1NoAutomated = parseState(JSON.stringify({
    version: 1,
    chats: { chat: validChat() },
  }));
  assert.deepEqual(v1NoAutomated.automated, {});

  const v2 = parseState(JSON.stringify({
    version: 2,
    chats: { chat: validChat() },
    swarms: { chat: [h1] },
  }));
  assert.equal(v2.chats.chat.shared, true);
  assert.deepEqual(v2.chats.chat.turnOrigins, {});
  assert.deepEqual(v2.automated.chat, [h1]);

  const badPayloads = [
    // Unknown versions
    JSON.stringify({ version: 0, chats: {} }),
    JSON.stringify({ version: 3, chats: {}, swarms: {} }),
    JSON.stringify({ version: "2", chats: {}, swarms: {} }),
    JSON.stringify({ chats: {} }),
    // Ambiguous mixed representations
    JSON.stringify({ version: 1, chats: {}, swarms: {} }),
    JSON.stringify({ version: 2, chats: {}, swarms: {}, automated: {} }),
    JSON.stringify({ version: 2, chats: {}, automated: {} }),
    JSON.stringify({ version: 2, chats: {} }),
    JSON.stringify({ version: 2, chats: { chat: validChat({ turnOrigins: { t1: "human" } }) }, swarms: {} }),
    JSON.stringify({
      version: 2,
      chats: { chat: validChat({ outbox: [{ content: "hi", role: "developer", entry: hex("e1"), part: 1, parts: 1, origin: "human" }] }) },
      swarms: {},
    }),
    JSON.stringify({
      version: 2,
      chats: { chat: validChat({ outbox: [{ content: "hi", role: "developer", entry: hex("e1"), part: 1, parts: 1, turnId: "t1" }] }) },
      swarms: {},
    }),
    JSON.stringify({ version: 1, chats: {}, extra: true }),
    JSON.stringify({ version: 2, chats: {}, swarms: {}, extra: true }),
    // Reserved prototype keys
    '{"version":1,"chats":{},"__proto__":{}}',
    '{"version":1,"chats":{"__proto__":' + JSON.stringify(validChat()) + "}}",
    '{"version":1,"chats":{"constructor":' + JSON.stringify(validChat()) + "}}",
    '{"version":1,"chats":{"prototype":' + JSON.stringify(validChat()) + "}}",
    '{"version":2,"chats":{},"swarms":{"__proto__":[]}}',
    '{"version":2,"chats":{},"swarms":{"Constructor":["' + h1 + '"]}}',
    '{"version":1,"chats":{"chat":' + JSON.stringify(validChat({ seen: {} })).replace('"seen":{}', '"seen":{"__proto__":1}') + "}}",
    '{"version":1,"chats":{"chat":' + JSON.stringify(validChat()).slice(0, -1) + ',"turnOrigins":{"constructor":"human"}}}}',
    // Bad hashes
    JSON.stringify({ version: 2, chats: {}, swarms: { chat: ["not-a-hash"] } }),
    JSON.stringify({ version: 2, chats: {}, swarms: { chat: ["a".repeat(63)] } }),
    JSON.stringify({ version: 2, chats: {}, swarms: { chat: ["g".repeat(64)] } }),
    JSON.stringify({ version: 2, chats: {}, swarms: { chat: [123] } }),
    JSON.stringify({ version: 2, chats: {}, swarms: { chat: h1 } }),
    JSON.stringify({ version: 1, chats: {}, automated: { chat: ["zz"] } }),
    // Malformed chat fields (no silent fallback)
    JSON.stringify({ version: 1, chats: { " chat": validChat() } }),
    JSON.stringify({ version: 1, chats: { "chat ": validChat() } }),
    JSON.stringify({ version: 2, chats: {}, swarms: { " chat": [h1] } }),
    JSON.stringify({ version: 2, chats: {}, swarms: { "chat ": [h1] } }),
    JSON.stringify({ version: 1, chats: {}, automated: { " chat ": [h1] } }),
    JSON.stringify({ version: 1, chats: Object.fromEntries(Array.from({ length: 65 }, (_, i) => [`chat-${i}`, validChat()])) }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ shared: "true" }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ lastSeq: -1 }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ sequence: 1.5 }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ createdAt: -5 }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ cursor: -1 }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ since: -1 }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ since: "100" }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ held: "yes" }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ others: -1 }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ failed: "1" }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ epoch: "" }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ privateTurn: "" }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ born: 42 }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ seen: [] }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ seen: { "bad-id": 1 } }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ seen: { [key(11)]: -1 } }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ injected: {} }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ injected: ["not-hex"] }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ turns: {} }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ turns: [-1] }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ inbox: {} }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ inbox: [{ id: "bad", name: "Sam", content: "hi", attempts: 0, retryAt: 0 }] }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ outbox: {} }) } }),
    JSON.stringify({ version: 1, chats: { chat: validChat({ outbox: [{ content: "hi", role: "unknown", entry: hex("e1"), part: 1, parts: 1 }] }) } }),
  ];

  for (const payload of badPayloads) {
    assert.throws(() => parseState(payload), `expected rejection for: ${payload.slice(0, 120)}`);
  }

  // Source file must remain completely untouched on failed load.
  const w = await world(t);
  const rawBad = JSON.stringify({ version: 2, chats: { chat: validChat({ turnOrigins: { t1: "human" } }) }, swarms: {} });
  await writeFile(w.stateFile, rawBad);
  await assert.rejects(() => w.view(), /invalid shared chat state/);
  assert.equal(await readFile(w.stateFile, "utf8"), rawBad);
});

test("parseState and recordAutomatedPrompt normalize case, merge duplicates, preserve oversize legacy records, and enforce hard safety caps", async (t) => {
  const h1 = hex("hash-1");
  const h2 = hex("hash-2");
  const h3 = hex("hash-3");

  // Case normalization + duplicate merging across within-array entries and case-variant agent keys.
  const merged = parseState(JSON.stringify({
    version: 2,
    chats: {},
    swarms: {
      "Agent-A": [h1.toUpperCase(), h2, h1],
      "agent-a": [h2.toUpperCase(), h3.toUpperCase()],
    },
  }));
  assert.deepEqual(merged.automated, { "agent-a": [h1, h2, h3] });

  // Duplicate-heavy array (5000 entries collapsing to 10 unique hashes) succeeds.
  const tenHashes = Array.from({ length: 10 }, (_, i) => hex(`dup-${i}`));
  const dupHeavy = Array.from({ length: 5000 }, (_, i) => tenHashes[i % 10].toUpperCase());
  const parsedDupHeavy = parseState(JSON.stringify({ version: 2, chats: {}, swarms: { chat: dupHeavy } }));
  assert.deepEqual(parsedDupHeavy.automated.chat, tenHashes);

  // Oversize legacy records (>256 hashes, >128 agent keys) load cleanly and are not truncated by recordAutomatedPrompt.
  const manyHashes = Array.from({ length: 300 }, (_, i) => hex(`legacy-hash-${i}`));
  const manySwarms = { CHAT: manyHashes.map((h) => h.toUpperCase()) };
  for (let i = 0; i < 150; i++) manySwarms[`Other-${i}`] = [hex(`other-${i}`)];
  const w = await world(t);
  await writeFile(w.stateFile, JSON.stringify({ version: 2, chats: { chat: validChat() }, swarms: manySwarms }));

  await w.chats.recordAutomatedPrompt("chat", "new-automated-prompt");
  const savedRaw = await readFile(w.stateFile, "utf8");
  const saved = JSON.parse(savedRaw);
  assert.equal(saved.version, 1);
  assert.equal(saved.swarms, undefined);
  assert.equal(saved.automated.chat.length, 301, "must not truncate >256 migrated hashes");
  assert.equal(Object.keys(saved.automated).length, 151, "must not drop >128 migrated agent keys");
  assert.ok(saved.automated.chat.includes(hex("new-automated-prompt")));
  assert.doesNotThrow(() => parseState(savedRaw), "written state must always parse cleanly");

  // Hard cap rejections in parseState.
  const tooManyPerAgent = Array.from({ length: MAX_AUTOMATED_PER_AGENT + 1 }, (_, i) => hex(`cap-a-${i}`));
  assert.throws(() => parseState(JSON.stringify({ version: 2, chats: {}, swarms: { chat: tooManyPerAgent } })), /hash limit/);

  const tooManyAgents = {};
  for (let i = 0; i < MAX_AUTOMATED_AGENTS + 1; i++) tooManyAgents[`a-${i}`] = [hex(`cap-k-${i}`)];
  assert.throws(() => parseState(JSON.stringify({ version: 2, chats: {}, swarms: tooManyAgents })), /agent key limit/);

  const tooManyTotal = {};
  const perAgent = MAX_AUTOMATED_PER_AGENT;
  const agentsNeeded = Math.floor(MAX_AUTOMATED_TOTAL / perAgent) + 1;
  for (let a = 0; a < agentsNeeded; a++) {
    tooManyTotal[`t-${a}`] = Array.from({ length: perAgent }, (_, i) => hex(`cap-t-${a}-${i}`));
  }
  assert.throws(() => parseState(JSON.stringify({ version: 2, chats: {}, swarms: tooManyTotal })), /hash limit/);

  const oversizedText = " ".repeat(MAX_STATE_BYTES + 1);
  assert.throws(() => parseState(oversizedText), /size limit/);

  // recordAutomatedPrompt fails closed at hard cap and on reserved keys without touching disk.
  const wCap = await world(t);
  const atCap = Array.from({ length: MAX_AUTOMATED_PER_AGENT }, (_, i) => hex(`at-cap-${i}`));
  const rawAtCap = JSON.stringify({ version: 2, chats: {}, swarms: { chat: atCap } });
  await writeFile(wCap.stateFile, rawAtCap);
  await assert.rejects(() => wCap.chats.recordAutomatedPrompt("chat", "one-too-many"), /hash limit/);
  await assert.rejects(() => wCap.chats.recordAutomatedPrompt("__proto__", "bad"), /invalid automated prompt provenance/);
  await assert.rejects(() => wCap.chats.recordAutomatedPrompt("Constructor", "bad"), /invalid automated prompt provenance/);
  await assert.rejects(() => wCap.chats.recordAutomatedPrompt(" chat", "bad"), /invalid automated prompt provenance/);
  await assert.rejects(() => wCap.chats.recordAutomatedPrompt("chat ", "bad"), /invalid automated prompt provenance/);
  assert.equal(await readFile(wCap.stateFile, "utf8"), rawAtCap);
});

test("v2 recovery preserves state fields, withholds v2 outbox items, keeps hashed and legacy unhashed swarm prompts private, and avoids historical replay", async (t) => {
  const w = await world(t);
  const rootId = key(99);
  const existingSeen = key(88);
  const hashedSwarmNotice = "[Buzz swarm] Hashed legacy swarm (22222222-2222-4222-8222-222222222222) — completed (1 worker).\n- [w-1] completed: done";
  const legacyUnhashedCompleted = formatSwarmWakeup({
    swarm_id: "33333333-3333-4333-8333-333333333333",
    title: "Unhashed completed swarm",
    state: "completed",
    workers: [{ roster_name: "bob-1", state: "completed", summary_excerpt: "Finished task" }],
  });
  const legacyUnhashedFailed = formatSwarmWakeup({
    swarm_id: "44444444-4444-4444-8444-444444444444",
    title: "Unhashed failed swarm",
    state: "partial_failed",
    workers: [{ roster_name: "charlie-1", state: "failed", last_error_code: "exit_1" }],
  });
  assert.equal(isLegacySwarmWakeup(legacyUnhashedCompleted), true);
  assert.equal(isLegacySwarmWakeup(legacyUnhashedFailed), true);
  assert.equal(isLegacySwarmWakeup("[Buzz swarm] Synthetic (55555555-5555-4555-8555-555555555555) — completed (2 workers)."), false);

  // Seed historical timeline entries before lastSeq = 2 that must never replay.
  w.say("user_message", "Old private question", "t-old");
  w.say("assistant_message", "Old private answer", "t-old");

  const seenAt = Math.floor(w.now / 1000) - 50;
  await writeFile(w.stateFile, JSON.stringify({
    version: 2,
    chats: {
      chat: validChat({
        root: rootId,
        lastSeq: 2,
        sequence: 2,
        createdAt: Math.floor(w.now / 1000) - 60,
        cursor: Math.floor(w.now / 1000) - 30,
        since: Math.floor(w.now / 1000) - 120,
        epoch: "e1",
        privateTurn: "t-priv",
        born: "wks_1",
        held: false,
        others: 3,
        failed: 1,
        seen: { [existingSeen]: seenAt },
        injected: [hex("already-injected")],
        turns: [Math.floor(w.now / 1000) - 40],
        inbox: [{ id: key(77), name: "Sam", content: "Pending teammate reply", attempts: 0, retryAt: 0 }],
        outbox: [
          { content: "Unverified v2 dev message", role: "developer", entry: hex("v2-dev"), part: 1, parts: 1 },
          { content: "Assistant: Unverified v2 assistant message", role: "assistant", entry: hex("v2-asst"), part: 1, parts: 1 },
        ],
      }),
    },
    swarms: {
      CHAT: [hex(hashedSwarmNotice).toUpperCase()],
    },
  }));

  const stateView = await w.view();
  assert.equal(stateView.shared, true);
  assert.equal(stateView.channel, CHANNEL);
  assert.equal(stateView.root, rootId);
  assert.equal(stateView.others, 3);

  // Poll ensures pending inbox reply is delivered and withheld v2 outbox items are NOT posted.
  await w.poll();
  assert.deepEqual(w.texts(), [], "v2 outbox items must be withheld");
  assert.deepEqual(w.prompts, [replyPrompt("Sam", "Pending teammate reply")]);

  // privateTurn stays private.
  w.say("user_message", "Private turn prompt", "t-priv");
  w.say("assistant_message", "Private turn answer", "t-priv");
  await w.end("t-priv");

  // Hashed v2 swarm prompt stays private.
  w.say("user_message", hashedSwarmNotice, "t-swarm-hashed");
  w.say("assistant_message", "Hashed swarm reply stays private", "t-swarm-hashed");
  await w.end("t-swarm-hashed");

  // Legacy unhashed swarm prompts (completed & partial_failed) stay private.
  w.say("user_message", legacyUnhashedCompleted, "t-swarm-unhashed-1");
  w.say("assistant_message", "Unhashed completed reply stays private", "t-swarm-unhashed-1");
  await w.end("t-swarm-unhashed-1");

  w.say("user_message", legacyUnhashedFailed, "t-swarm-unhashed-2");
  w.say("assistant_message", "Unhashed failed reply stays private", "t-swarm-unhashed-2");
  await w.end("t-swarm-unhashed-2");

  // Order Up wake, mixed turn, and missing-origin turn stay private.
  w.say("user_message", "[Order Up] Run SYNTH-10 — status", "t-ou", { messageId: "order-up-wake:ev-10" });
  w.say("assistant_message", "Order Up reply stays private", "t-ou");
  await w.end("t-ou");

  w.say("user_message", "Mixed owner prompt", "t-mix");
  w.say("user_message", legacyUnhashedCompleted, "t-mix");
  w.say("assistant_message", "Mixed assistant reply stays private", "t-mix");
  await w.end("t-mix");

  w.say("assistant_message", "Missing-origin reply stays private", "t-no-user");
  await w.end("t-no-user");

  // New human turn posts cleanly to retained root without replaying old messages.
  await w.turn("t-human", "Fresh owner question", "Fresh owner answer");

  assert.deepEqual(w.texts(), ["Mixed owner prompt", "Fresh owner question", "Assistant: Fresh owner answer"]);
  assert.ok(w.posts.every((post) => post.metadata.root === rootId));

  // Converted state on disk is now clean v1 with preserved fields.
  const onDisk = JSON.parse(await readFile(w.stateFile, "utf8"));
  assert.equal(onDisk.version, 1);
  assert.equal(onDisk.swarms, undefined);
  assert.deepEqual(onDisk.automated, { chat: [hex(hashedSwarmNotice)] });
  assert.equal(onDisk.chats.chat.root, rootId);
  assert.equal(onDisk.chats.chat.born, "wks_1");
  assert.equal(onDisk.chats.chat.others, 3);
  assert.equal(onDisk.chats.chat.failed, 1);
  assert.equal(onDisk.chats.chat.privateTurn, undefined);
  assert.equal(onDisk.chats.chat.seen[existingSeen], seenAt);
  assert.ok(onDisk.chats.chat.injected.includes(hex("already-injected")));
});

test("v1 outbox verification retains verified human items, withholds unverified items, and pins turnOrigins against eviction", async (t) => {
  // Build >128 turnOrigins where "t-pinned" is the oldest entry.
  const manyOrigins = { "t-pinned": "human", "t-auto": "automated" };
  for (let i = 0; i < 150; i++) manyOrigins[`t-newer-${i}`] = "human";

  const parsed = parseState(JSON.stringify({
    version: 1,
    chats: {
      chat: validChat({
        turnOrigins: manyOrigins,
        outbox: [
          { content: "Verified dev", role: "developer", entry: hex("o1"), part: 1, parts: 1, origin: "human", turnId: "t-pinned" },
          { content: "Assistant: Verified asst", role: "assistant", entry: hex("o2"), part: 1, parts: 1, origin: "human", turnId: "t-pinned" },
          { content: "Legacy unverified dev", role: "developer", entry: hex("o3"), part: 1, parts: 1 },
          { content: "Assistant: Automated turn asst", role: "assistant", entry: hex("o4"), part: 1, parts: 1, origin: "human", turnId: "t-auto" },
          { content: "Assistant: Missing turn asst", role: "assistant", entry: hex("o5"), part: 1, parts: 1, origin: "human", turnId: "t-missing" },
        ],
      }),
    },
    automated: {},
  }));

  assert.equal(parsed.chats.chat.outbox.length, 2);
  assert.deepEqual(parsed.chats.chat.outbox.map((i) => i.content), ["Verified dev", "Assistant: Verified asst"]);
  assert.equal(parsed.chats.chat.turnOrigins["t-pinned"], "human", "outbox-referenced turnId must be pinned");

  // Flush posts only the verified items and keeps wire --paseo-transcript metadata unchanged.
  const w = await world(t);
  await writeFile(w.stateFile, JSON.stringify({
    version: 1,
    chats: { chat: parsed.chats.chat },
    automated: {},
  }));
  await w.view();
  await w.poll();
  assert.deepEqual(w.texts(), ["Verified dev", "Assistant: Verified asst"]);
  assert.equal("origin" in w.posts[0].metadata, false);
  assert.equal("turnId" in w.posts[0].metadata, false);

  // publish() pins outbox turnIds across >128 subsequent turns when send fails transiently.
  const wPin = await world(t);
  await wPin.set(true);
  wPin.fail = (_cmd, args) => args.includes("send");
  await wPin.turn("t-first", "Pinned question", "Pinned answer");
  for (let i = 0; i < 140; i++) {
    wPin.say("user_message", "[Order Up] Run SYNTH — ping", `t-ou-${i}`, { messageId: `order-up-wake:p-${i}` });
    await wPin.end(`t-ou-${i}`);
  }
  await wPin.chats.close();
  wPin.start();
  wPin.fail = null;
  await wPin.view();
  await wPin.poll();
  assert.deepEqual(wPin.texts(), ["Pinned question", "Assistant: Pinned answer"]);
});

test("v2 recovery handles interrupted writes, leftover partial .tmp, restart, repeat reads, and second save", async (t) => {
  const w = await world(t);
  const h1 = hex("interrupted-swarm-1");
  const v2Raw = JSON.stringify({
    version: 2,
    chats: { chat: validChat({ root: null, lastSeq: 0, sequence: 0 }) },
    swarms: { chat: [h1] },
  });
  await writeFile(w.stateFile, v2Raw);
  // Leftover partial .tmp file from an interrupted earlier write must not break reads.
  await writeFile(`${w.stateFile}.tmp`, '{"version":1,"chats":');

  assert.equal((await w.view()).shared, true);
  assert.equal((await w.view()).shared, true, "repeat read succeeds");

  // Blocked .tmp fails atomically and leaves the v2 source file untouched.
  await rm(`${w.stateFile}.tmp`);
  await mkdir(`${w.stateFile}.tmp`);
  await assert.rejects(() => w.chats.recordAutomatedPrompt("chat", "blocked-save"));
  assert.equal(await readFile(w.stateFile, "utf8"), v2Raw, "source v2 file untouched on blocked .tmp");

  // Unblock .tmp, first save converts to v1.
  await rm(`${w.stateFile}.tmp`, { recursive: true });
  await w.chats.recordAutomatedPrompt("chat", "first-save");
  const afterFirst = JSON.parse(await readFile(w.stateFile, "utf8"));
  assert.equal(afterFirst.version, 1);
  assert.deepEqual(afterFirst.automated.chat, [h1, hex("first-save")]);

  // Restart, repeat read, and second save all succeed cleanly.
  await w.chats.close();
  w.start();
  assert.equal((await w.view()).shared, true);
  await w.chats.recordAutomatedPrompt("chat", "second-save");
  const afterSecond = JSON.parse(await readFile(w.stateFile, "utf8"));
  assert.equal(afterSecond.version, 1);
  assert.deepEqual(afterSecond.automated.chat, [h1, hex("first-save"), hex("second-save")]);
});

test("sharing reads the current channel even while a prior workspace lookup is pending", async (t) => {
  const { createThreads } = await import("./channels/server/threads.mjs");
  const background = Promise.withResolvers();
  let channel = CHANNEL;
  const threads = createThreads({ owner: OWNER, exec: async () => {
    const entry = { directory: "engineering", channel };
    if (entry.channel === CHANNEL) await background.promise;
    return { code: 0, stdout: JSON.stringify({ workspaces: [entry], shared: [] }) };
  } });
  t.after(() => threads.close());
  const w = await world(t, { bound: () => {
    const current = threads.bound();
    background.resolve();
    return current;
  } });
  const earlier = threads.bound();
  channel = OTHER;
  await w.set(true);
  assert.equal((await earlier)[0].channel, CHANNEL);
  assert.equal(JSON.parse(await readFile(w.stateFile, "utf8")).chats.chat.channel, OTHER);
});
