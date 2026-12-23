// Two assistants that follow each other must not wake each other forever, even
// while one of them also waits on a long delegation. Paseo 0.19 and 0.21 looped
// in that case. Runs the image's real daemon, subscriptions and message queue;
// only the model provider is scripted.
// Usage: node test-finish-cycles.mjs [@getpaseo/server directory]
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = process.argv[2] ?? "/opt/paseo/packages/server";
const load = (file) => import(pathToFileURL(path.join(root, "dist/server/server", file)));
const { createPaseoDaemon, loadConfig, createRootLogger } = await load("exports.js");
const { MockLoadTestAgentClient, MockLoadTestAgentSession } = await load("agent/providers/mock-load-test-agent.js");

const work = await mkdtemp("/tmp/finish-cycles-");
process.env.HOME = work;
process.env.PASEO_PASSWORD = "test";
const logger = createRootLogger({ level: "silent" });
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Prompts each agent received, by name. A turn that starts with HOLD ends on release. */
const prompts = { a: [], b: [], worker: [] };
let release;
const held = new Promise((resolve) => { release = resolve; });
const textOf = (prompt) => typeof prompt === "string" ? prompt : prompt.map((block) => block.text ?? "").join("\n");

class Session extends MockLoadTestAgentSession {
  async startTurn(prompt) {
    const text = textOf(prompt), turnId = randomUUID(), provider = "claude";
    prompts[this.name].push(text);
    void (async () => {
      await sleep(5);
      this.emit({ type: "turn_started", provider, turnId });
      if (text.includes("HOLD")) await held;
      this.emit({ type: "timeline", provider, turnId, item: { type: "assistant_message", text: `${this.name} done`, messageId: randomUUID() } });
      this.emit({ type: "turn_completed", provider, turnId });
    })();
    return { turnId };
  }
}
class Client extends MockLoadTestAgentClient {
  async createSession(config) {
    const session = new Session({ config, sessionId: randomUUID(), history: [], logger });
    session.name = config.title;
    return session;
  }
}

let daemon;
try {
  const provider = new Client(logger);
  provider.provider = "claude"; // The base constructor sets the mock's own ID.
  daemon = await createPaseoDaemon({
    ...loadConfig(work), paseoHome: work, listen: "127.0.0.1:0", relay: { enabled: false },
    mcpInjectIntoAgents: false, agentClients: { claude: provider },
  }, logger, { lazyTerminalWorker: true });
  await daemon.start();
  const { agentManager } = daemon;
  const subscriptions = agentManager.awaitedAgents;
  const ids = {};
  for (const title of Object.keys(prompts)) {
    ids[title] = (await agentManager.createAgent({ provider: "claude", cwd: work, title }, randomUUID(), {})).id;
  }
  const follow = (from, to) => subscriptions.subscribe({ subscriberAgentId: ids[from], targetAgentId: ids[to] });
  const run = async (name, text) => { for await (const _event of agentManager.streamAgent(ids[name], text)); };
  const turns = () => prompts.a.length + prompts.b.length;

  const working = run("worker", "HOLD the long delegation");
  await sleep(100);
  await follow("a", "b");
  await follow("b", "a");
  await subscriptions.subscribe({ subscriberAgentId: ids.b, targetAgentId: ids.worker, initiallyActive: true });

  // Paseo sends a notice about 2 s after an agent settles, so a loop never leaves
  // a 5 s gap. Stop early at the cap instead of following a loop.
  const quiet = async (cap) => {
    for (let last = turns(), since = Date.now(); Date.now() - since < 5000; await sleep(100)) {
      if (turns() !== last) [last, since] = [turns(), Date.now()];
      assert.ok(last <= cap, `the agents keep waking each other: ${last} turns, expected at most ${cap}`);
    }
  };

  // A person starts one turn on each side while the worker is still running:
  // each side may hear once that the other finished.
  await Promise.all([run("a", "Coordinate with b"), run("b", "Coordinate with a")]);
  await quiet(4);

  // The follows still work: the worker's result reaches b, and b's answer to it
  // reaches a. Then both agents stay quiet.
  release();
  await working;
  await quiet(6);
  assert.ok(prompts.b.some((text) => text.includes("worker done")), "b hears that the worker finished");
  assert.ok(prompts.a.some((text) => text.includes("b done")), "a hears that b finished");
  console.log(`finish-subscription cycle ok (${turns()} turns)`);

  // The assistant's instructions rely on how these tools subscribe the caller.
  const { host, port } = daemon.getListenTarget();
  const call = async (name, args, caller) => {
    const response = await fetch(`http://${host}:${port}/_internal/mcp/agents${caller ? `?callerAgentId=${caller}` : ""}`, {
      method: "POST", headers: { Authorization: "Bearer test", Accept: "application/json, text/event-stream", "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } }),
      signal: AbortSignal.timeout(10_000),
    });
    const body = await response.text();
    const { result } = JSON.parse(body.split("\n").find((line) => line.startsWith("data: "))?.slice(6) ?? body);
    assert.ok(result && !result.isError, `${name}: ${body.slice(0, 600)}`);
    return result.structuredContent;
  };
  Object.assign(prompts, { parent: [], delegated: [] });
  const model = { provider: "claude/ten-second-stream" };
  const { agentId: parent } = await call("create_agent", { ...model, title: "parent", initialPrompt: "Start", cwd: work });
  const created = await call("create_agent", { ...model, title: "delegated", initialPrompt: "Do the work" }, parent);
  assert.equal(created.subscribed, true, "create_agent subscribes the caller");
  const prompt = async (text) => (await call("send_agent_prompt", { agentId: ids.worker, prompt: text }, parent)).subscribed;
  assert.equal(await prompt("Again"), false, "a prompt alone does not subscribe");
  await call("subscribe_agent", { agentId: ids.worker }, parent);
  assert.equal(await prompt("Once more"), true);
  console.log("delegation tools subscribe the caller as the assistant is told");
} finally {
  release();
  await Promise.race([daemon?.stop().catch(() => {}), sleep(5000)]);
  await rm(work, { recursive: true, force: true });
}
process.exit(0);
