import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { createSharedChats, MAX_UNATTENDED, parsePeople, replyPrompt } from "./channels/server/shared-chats.mjs";
import * as copy from "./channels/server/scrub.mjs";
import * as recorder from "./recorder/server/recorder.mjs";

const key = (n) => n.toString(16).padStart(64, "0");
const hex = (value) => createHash("sha256").update(value).digest("hex");
const OWNER = key(1), GATEWAY = key(2), MATE = key(3), MATE_GATEWAY = key(4), STRANGER = key(5);
const CHANNEL = "11111111-1111-4111-8111-111111111111", OTHER = "22222222-2222-4222-8222-222222222222";
const people = parsePeople(JSON.stringify([{ name: "Sam", keys: [MATE, MATE_GATEWAY] }]));

/** A daemon with one chat, a relay that keeps what is posted, and a clock. */
async function world(t, options = {}) {
  const dir = await mkdtemp(path.join(tmpdir(), "shared-chats-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const w = {
    now: 1_800_000_000_000, epoch: "e1", entries: [], posts: [], events: [], prompts: [], logs: [], fail: null, seq: 0,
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
  w.say = (type, text, turnId) => { w.seq += 1; w.entries.push({ seqStart: w.seq, seqEnd: w.seq, turnId, item: { type, text } }); };
  const api = { agents: { ref: () => ({
    refresh: async () => ({ agent: w.agent }),
    timeline: { refetch: async () => ({ epoch: w.epoch, entries: w.entries, hasOlder: false }) },
  }) } };
  const hooks = new Map();
  w.start = () => {
    w.chats = createSharedChats({ owner: OWNER, people: options.people ?? people, home: "/home/x", stateFile: w.stateFile, exec, intervalMs: 1e8,
      now: () => w.now, sleep: async (ms) => { w.now += Math.ceil(ms); }, log: (line) => w.logs.push(line),
      bound: async () => [{ directory: "engineering", channel: CHANNEL, name: "engineering" }, { directory: "@x", channel: OTHER, name: "x", can_post: false }] });
    w.chats.register({ addHook: (name, handler) => { hooks.set(name, handler); return () => {}; } });
  };
  w.start();
  t.after(() => w.chats.close());
  w.end = (turnId) => hooks.get("agent.turn.after")({ agent: w.agent, turnId, outcome: { kind: "completed" } }, { paseo: api });
  w.turn = async (turnId, ask, answer) => { w.say("user_message", ask, turnId); w.say("tool_call", "TOOL OUTPUT", turnId); w.say("assistant_message", answer, turnId); await w.end(turnId); };
  w.set = (shared) => w.chats.set("chat", shared, api);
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
