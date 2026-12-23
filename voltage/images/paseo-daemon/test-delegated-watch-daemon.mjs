// End to end: the buzz-channels plugin in a real local Paseo daemon tells the
// parent assistant about a delegated worker's question and lost contact, in
// the parent's own timeline, once, across daemon restarts.
//
// Needs stock Paseo under PASEO_TEST_PREFIX (as the client tests do):
//   npm install --prefix "$prefix" --ignore-scripts @getpaseo/cli@0.19.1
//   PASEO_TEST_PREFIX="$prefix" node voltage/images/paseo-daemon/test-delegated-watch-daemon.mjs
// A fake ACP server stands in for the parent assistant and for the worker's
// `buzz acp-bridge`; a fake `buzz` serves the thread and transcript reads.
import assert from "node:assert/strict";
import { spawn, execFile } from "node:child_process";
import { chmod, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const prefix = process.env.PASEO_TEST_PREFIX;
if (!prefix) {
  console.log("test-delegated-watch-daemon: skipped (set PASEO_TEST_PREFIX)");
  process.exit(0);
}
const here = path.dirname(fileURLToPath(import.meta.url));
const paseoBin = path.join(prefix, "node_modules", ".bin");
const OWNER = "0".repeat(63) + "1";
const AGENT = "a".repeat(64);
const CHANNEL = "12345678-1234-1234-1234-123456789abc";
const ROOT = "d".repeat(64);
const BLOCKED_ID = "c".repeat(64);
const HANG_ID = "b".repeat(64);
const PORT = 6800 + Math.floor(Math.random() * 100);

const work = await mkdtemp(path.join(tmpdir(), "watch-daemon-"));
const home = path.join(work, "home"), stubs = path.join(work, "stubs"), fixtures = path.join(work, "fixtures");
await Promise.all([mkdir(home), mkdir(stubs), mkdir(fixtures)]);

// One fake: `buzz acp-bridge …` and `fake-acp` speak ACP; other `buzz` reads serve fixtures.
const fake = `#!/usr/bin/env node
const fs = require("node:fs"), crypto = require("node:crypto"), readline = require("node:readline");
const args = process.argv.slice(2), fixtures = ${JSON.stringify(fixtures)};
const fixture = (name, fallback) => { try { return fs.readFileSync(fixtures + "/" + name, "utf8"); } catch { return fallback; } };
if (args[0] === "acp-bridge" || process.argv[1].endsWith("fake-acp")) {
  const role = args[0] === "acp-bridge" ? "worker" : "parent";
  const send = (m) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...m }) + "\\n");
  readline.createInterface({ input: process.stdin }).on("line", (line) => {
    const { id, method, params } = JSON.parse(line);
    if (id === undefined) {
      if (method === "session/cancel") fs.appendFileSync(fixtures + "/" + role + "-prompts.jsonl", JSON.stringify({ cancel: true }) + "\\n");
      return;
    }
    if (method === "initialize") return send({ id, result: { protocolVersion: 1, agentCapabilities: { loadSession: true } } });
    if (method === "session/new") return send({ id, result: { sessionId: crypto.randomUUID() } });
    if (method === "session/load" || method === "session/set_model") return send({ id, result: {} });
    if (method !== "session/prompt") return send({ id, error: { code: -32601, message: "unsupported" } });
    const text = params.prompt.filter((i) => i.type === "text").map((i) => i.text).join("\\n");
    fs.appendFileSync(fixtures + "/" + role + "-prompts.jsonl", JSON.stringify({ text }) + "\\n");
    const update = (u) => send({ method: "session/update", params: { sessionId: params.sessionId, update: u } });
    const link = (callId) => update({ sessionUpdate: "tool_call", toolCallId: callId, title: "Buzz thread", kind: "other", status: "completed",
      rawOutput: { url: "buzz://message?channel=${CHANNEL}&id=${ROOT}" } });
    if (role === "worker") link("buzz-thread:${ROOT}");
    if (role === "worker" && text.includes("NOSLOT")) {
      update({ sessionUpdate: "tool_call", toolCallId: "buzz-thread:signed:${CHANNEL}:${ROOT}:${BLOCKED_ID}",
        title: "Buzz prompt signed", kind: "other", status: "completed" });
      return send({ id, result: { stopReason: "end_turn" } });
    }
    if (text.includes("HANG")) return update({ sessionUpdate: "tool_call", toolCallId: "buzz-thread:signed:${CHANNEL}:${ROOT}:${HANG_ID}",
      title: "Buzz prompt signed", kind: "other", status: "completed" });
    if (text.includes("HOLD")) {
      // A long parent turn: the watch's notice must wait for it, not cancel it.
      return setTimeout(() => {
        fs.appendFileSync(fixtures + "/" + role + "-prompts.jsonl", JSON.stringify({ done: text }) + "\\n");
        send({ id, result: { stopReason: "end_turn" } });
      }, 8000);
    }
    if (text.includes("CRASH")) return send({ id, error: { code: -32603, message: "Worker failed because the agent process exited unexpectedly. Automatic retry queued. Do not resend. Buzz prompt ${ROOT}" } });
    if (text.includes("FAIL")) link("buzz-thread:${ROOT}:${ROOT}");
    if (text.includes("FAIL")) return send({ id, error: { code: -32603, message: "lost contact with the agent's turn: no activity for 120s. It may still be running; check the thread in Buzz." } });
    if (text.includes("CANCEL")) return send({ id, result: { stopReason: "cancelled" } });
    update({ sessionUpdate: "agent_message_chunk", content: { type: "text", text: "ack" } });
    if (role === "worker") link("buzz-thread:${ROOT}:" + crypto.randomBytes(32).toString("hex"));
    send({ id, result: { stopReason: "end_turn" } });
    // The real bridge forwards the worker's thread replies after the prompt ended
    // as session updates outside any turn (acp_bridge on a reply with no pending prompt).
    const late = text.match(/LATE (.*)$/s);
    if (role === "worker" && late) setTimeout(() => update({ sessionUpdate: "agent_message_chunk", content: { type: "text", text: late[1] } }), 1500);
  });
} else if (args.includes("messages") && args.includes("thread")) {
  process.stdout.write(fixture("thread.json", "[]"));
} else if (args.includes("agents") && args.includes("turn")) {
  process.stdout.write(fixture("turn.json", '{"status":"pending"}'));
} else process.exit(1);
`;
await writeFile(path.join(stubs, "buzz"), fake);
await writeFile(path.join(stubs, "fake-acp"), fake);
await chmod(path.join(stubs, "buzz"), 0o755);
await chmod(path.join(stubs, "fake-acp"), 0o755);

const model = [{ id: "m", label: "m", isDefault: true }];
await writeFile(path.join(home, "config.json"), JSON.stringify({
  version: 1,
  daemon: { listen: `127.0.0.1:${PORT}`, relay: { enabled: false } },
  features: { dictation: { enabled: false }, voiceMode: { enabled: false } },
  pluginsEnabled: true,
  plugins: { "buzz-channels": { source: "directory", path: path.join(here, "channels"), enabled: true } },
  agents: { providers: {
    assistant: { extends: "acp", label: "Assistant", command: [path.join(stubs, "fake-acp")], models: model },
    brokkr: { extends: "acp", label: "Brokkr", command: ["buzz", "acp-bridge", "--agent", AGENT, "--owner", OWNER], models: model },
  } },
}));

const env = { ...process.env, PATH: `${stubs}:${paseoBin}:${process.env.PATH}`, PASEO_HOME: home,
  BUZZ_PASEO_OWNER: OWNER, BUZZ_PASEO_WATCH_INTERVAL_MS: "1500" };
delete env.PASEO_AGENT_ID;
const paseo = async (args, extra = {}) => {
  const { stdout } = await promisify(execFile)(path.join(paseoBin, "paseo"), [...args, "--home", home], { env: { ...env, ...extra }, cwd: work });
  return stdout;
};
const json = async (args, extra) => JSON.parse(await paseo([...args, "--json"], extra));
let daemon = null;
const startDaemon = async () => {
  daemon = spawn(path.join(paseoBin, "paseo"), ["daemon", "run", "--home", home], { env, cwd: work, stdio: ["ignore", "ignore", "ignore"], detached: true });
  for (let n = 0; n < 120; n++) {
    try {
      const plugins = await json(["plugin", "ls"]);
      if (plugins.some((plugin) => plugin.id === "buzz-channels" && plugin.status === "running")) return;
    } catch { /* Not ready yet. */ }
    await sleep(500);
  }
  throw new Error("the daemon or the buzz-channels plugin did not start");
};
const stopDaemon = async (hard = false) => {
  try { process.kill(-daemon.pid, hard ? "SIGKILL" : "SIGTERM"); } catch { /* Gone. */ }
  await new Promise((resolve) => (daemon.exitCode !== null ? resolve() : daemon.once("exit", resolve)));
  await sleep(500);
};
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const now = () => Math.floor(Date.now() / 1000);
let serial = 0;
const post = (pubkey, at, content, reply = ROOT) => ({ id: (++serial).toString(16).padStart(64, "e"), pubkey, kind: 9, created_at: at, content,
  tags: [["h", CHANNEL], ["e", ROOT, "", "root"], ["e", reply, "", "reply"]] });
const GATEWAY = "f".repeat(64);
const thread = [];
const setThread = () => writeFile(path.join(fixtures, "thread.json"), JSON.stringify(thread));
/** The watch's notices in the parent's timeline: agent messages from the worker. */
const notices = async (parent, child) => (await json(["agent", "logs", parent])).items
  .filter((item) => item.agentMessage?.sender?.id === child && item.agentMessage.text.startsWith("[Buzz worker]"))
  .map((item) => item.agentMessage.text);
const until = async (what, check, ms = 60_000) => {
  for (const end = Date.now() + ms; Date.now() < end; await sleep(500)) if (await check()) return;
  throw new Error(`timed out waiting for ${what}`);
};
const parentPrompts = async () => (await readFile(path.join(fixtures, "parent-prompts.jsonl"), "utf8").catch(() => "")).trim().split("\n").filter(Boolean);

try {
  await startDaemon();
  const parent = (await json(["run", "--provider", "assistant/m", "--cwd", work, "Delegate the flaky test fix"])).agentId;
  // The assistant's delegation: a child of the parent on the worker's bridge.
  const child = (await json(["run", "--provider", "brokkr/m", "--cwd", work, "Fix the flaky test"], { PASEO_AGENT_ID: parent })).agentId;
  assert.equal((await json(["agent", "inspect", child])).ParentAgentId, parent);

  // 1. The reported case: after its turn ended, the worker asks in a plain reply.
  // Posted just after the turn the hooks recorded; it counts once the worker has been quiet a minute.
  const saved = JSON.parse(await readFile(path.join(home, "buzz-delegated-watch.json"), "utf8"));
  const question = post(AGENT, saved.children[child].turn.endedAt + 1, "Which base branch should the fix target?");
  thread.push(question);
  await setThread();
  await until("the question notice in the parent", async () => (await notices(parent, child)).length === 1, 120_000);
  let seen = await notices(parent, child);
  assert.match(seen[0], /: Waiting on an answer\nTask: Fix the flaky test\n/);
  assert.match(seen[0], /Open worker chat/);
  assert.doesNotMatch(seen[0], /buzz:\/\//);
  await until("the idle parent to wake on it", async () => (await parentPrompts()).some((line) => line.includes("Which base branch")));
  console.log("ok: question delivered to the parent's timeline and woke it");

  // 2. Restart with no hook, turn or app: nothing repeats; the watch is running again.
  await stopDaemon();
  await startDaemon();
  await sleep(6000);
  assert.equal((await notices(parent, child)).length, 1, "a restart does not deliver the question again");
  console.log("ok: no duplicate after a daemon restart");

  // 3. A canceled turn and a completed turn with chatter raise nothing.
  thread.push(post(OWNER, now(), "Target main."));
  await setThread();
  await paseo(["agent", "send", child, "--prompt", "CANCEL this"]);
  thread.push(post(AGENT, now(), "Pushed the branch; CI is running."));
  await setThread();
  await paseo(["agent", "send", child, "--prompt", "Keep going"]);
  await sleep(6000);
  assert.equal((await notices(parent, child)).length, 1, "cancellation, completion and chatter raise nothing");
  console.log("ok: no alert for a canceled or completed turn or routine chatter");

  // 4. A failed turn (the bridge's silence timeout) is lost contact; a completed transcript restores it.
  //    The parent is busy in a long turn meanwhile: the notice waits for it, and nothing cancels it.
  await paseo(["agent", "send", parent, "--no-wait", "--prompt", "HOLD while the worker runs"]);
  await until("the parent to run", async () => (await json(["agent", "inspect", parent])).Status === "running");
  const failStart = now();
  await paseo(["agent", "send", child, "--prompt", "FAIL now"]).catch(() => {});
  await until("the lost contact notice", async () => (await notices(parent, child)).length === 2);
  seen = await notices(parent, child);
  assert.match(seen[1], /: Lost contact \(unconfirmed\)\n/);
  await until("the parent to take the notice", async () => (await parentPrompts()).some((line) => line.includes("Lost contact")));
  const order = (await parentPrompts()).map((line) => JSON.parse(line));
  const held = order.findIndex((entry) => entry.done?.startsWith("HOLD"));
  const lostAt = order.findIndex((entry) => entry.text?.includes("Lost contact"));
  assert.ok(held >= 0 && held < lostAt, "the notice reached the parent only after its running turn finished");
  assert.ok(!order.some((entry) => entry.cancel), "the notice cancelled no parent turn");
  console.log("ok: a notice waits for the parent's running turn and cancels nothing");
  assert.match(seen[1], /lost contact with the agent's turn/);
  await writeFile(path.join(fixtures, "turn.json"), JSON.stringify({ status: "completed", turn: { triggering_event_ids: [ROOT], started_at: new Date((failStart + 1) * 1000).toISOString(), ended_at: new Date().toISOString(), stop_reason: "end_turn" } }));
  await until("the contact restored notice", async () => (await notices(parent, child)).length === 3);
  assert.match((await notices(parent, child))[2], /: Contact restored\n/);
  console.log("ok: lost contact, then contact restored");

  // 5. A turn that vanishes: the daemon dies mid-turn; after a restart the
  //    saved turn is reconciled into lost contact, then a manager notice confirms the end.
  await writeFile(path.join(fixtures, "turn.json"), JSON.stringify({ status: "pending" }));
  await paseo(["agent", "send", child, "--no-wait", "--prompt", "HANG here"]);
  // The bridge posts the prompt in the thread; the manager's notice will reply to it.
  const hangPrompt = { ...post(GATEWAY, now(), "@Brokkr HANG here"), id: HANG_ID };
  thread.push(hangPrompt);
  await setThread();
  await until("the worker to run", async () => (await json(["agent", "inspect", child])).Status === "running");
  await until("the signed prompt before the interrupted completion", async () => (await json(["agent", "logs", child])).items
    .some((item) => item.callId === `buzz-thread:signed:${CHANNEL}:${ROOT}:${HANG_ID}`));
  await stopDaemon(true);
  await startDaemon();
  await until("the vanished turn notice", async () => (await notices(parent, child)).length === 4, 200_000);
  assert.match((await notices(parent, child))[3], /without a result or a completion callback/);
  thread.push(post(AGENT, now(), "This thread's agent session ended. My owner, or a gateway they delegated, can restore its last checkpoint by mentioning me here; otherwise mention me in a new thread.", hangPrompt.id));
  await setThread();
  await until("the confirmed end notice", async () => (await notices(parent, child)).length === 5);
  assert.match((await notices(parent, child))[4], /: Ended \(confirmed\)\n/);
  console.log("ok: vanished turn after a hard restart is lost contact; a manager notice confirms the end");

  // 6. The live miss: the bridge forwards a question posted after the turn ended into the
  //    child's timeline outside any turn. No completion callback carried it, so it is still news.
  const parent2 = (await json(["run", "--provider", "assistant/m", "--cwd", work, "Delegate the colour pick"])).agentId;
  const lateQuestion = "Which colour should the test card use?";
  const child2 = (await json(["run", "--provider", "brokkr/m", "--cwd", work, `Pick a colour LATE ${lateQuestion}`], { PASEO_AGENT_ID: parent2 })).agentId;
  await until("the bridge to forward the late reply", async () => (await json(["agent", "logs", child2])).items
    .some((item) => item.type === "assistant_message" && item.text.includes(lateQuestion)));
  const saved2 = JSON.parse(await readFile(path.join(home, "buzz-delegated-watch.json"), "utf8"));
  // The watch's reads of a turn's window: Paseo filters `--since` on millisecond item timestamps,
  // and the epoch reads the whole history.
  const turn2 = saved2.children[child2].turn;
  assert.ok(Number.isSafeInteger(turn2.startedAtMs) && turn2.endedAtMs >= turn2.startedAtMs, "the hooks timed the turn in milliseconds");
  const since = async (ms) => (await json(["agent", "logs", child2, "--since", new Date(ms).toISOString()])).items;
  const [all, sinceStart, sinceEnd] = [await since(0), await since(turn2.startedAtMs), await since(turn2.endedAtMs)];
  assert.ok(all.length >= sinceStart.length && sinceStart.length > sinceEnd.length, "the turn's own items fall between its start and end");
  assert.ok(sinceEnd.some((item) => item.type === "assistant_message" && item.text.includes(lateQuestion)), "the forwarded reply is after the end");
  assert.ok(!sinceStart.slice(0, sinceStart.length - sinceEnd.length).some((item) => item.type === "assistant_message" && item.text.includes(lateQuestion)));
  thread.push(post(AGENT, saved2.children[child2].turn.endedAt + 1, lateQuestion));
  await setThread();
  await until("the late question notice in the parent", async () => (await notices(parent2, child2)).length === 1, 120_000);
  assert.match((await notices(parent2, child2))[0], /: Waiting on an answer\n/);
  console.log("ok: a question the bridge forwarded after the turn ended still reaches the parent");

  await paseo(["agent", "send", child2, "--prompt", "CRASH now"]).catch(() => {});
  await until("the crash notice", async () => (await notices(parent2, child2)).length === 2);
  const crash = (await notices(parent2, child2))[1];
  assert.match(crash, /Lost contact/);
  assert.match(crash, /agent process exited unexpectedly.*Automatic retry queued/);
  const state = JSON.parse(await readFile(path.join(home, "buzz-delegated-watch.json"), "utf8"));
  assert.equal(state.children[child2].turn.outcome, "failed");
  console.log("ok: a crash reaches the originating parent with retry status");

  await stopDaemon();
  await startDaemon();
  await sleep(6000);
  assert.equal((await notices(parent, child)).length, 5, "no notice repeats after another restart");
  console.log("ok: five notices, each once, across three restarts");

  await paseo(["agent", "send", child, "--prompt", "NOSLOT"]);
  const ended = post(AGENT, now(), "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", BLOCKED_ID);
  ended.tags.push(["buzz-bind-abandoned", "1", "9".repeat(64)]);
  thread.push(ended);
  await setThread();
  await until("confirmed abandoned startup", async () => (await notices(parent, child)).length === 6);
  const failure = (await notices(parent, child))[5];
  assert.ok(failure.includes("show_worker_chat") && failure.includes("Ended (confirmed)") && failure.includes("retry in a new thread"));
  await stopDaemon();
  await startDaemon();
  await sleep(6000);
  assert.equal((await notices(parent, child)).length, 6);
  assert.match(failure, /Check for later pickup or reassignment first/);
  const prompts = await readFile(path.join(fixtures, "worker-prompts.jsonl"), "utf8");
  assert.equal(prompts.split("\n").filter(line => line.includes("NOSLOT")).length, 1, "the failed prompt is never resent");
  console.log("ok: confirmed startup failure reaches its parent once across restart");
} finally {
  if (daemon) await stopDaemon().catch(() => {});
  if (!process.env.KEEP_WATCH_DAEMON_TEST) await rm(work, { recursive: true, force: true });
  else console.log(`kept ${work}`);
}
console.log("test-delegated-watch-daemon: ok");
