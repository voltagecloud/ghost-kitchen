// Integration test against the real installed, patched Paseo 0.22.4 daemon
// (`createAgentCommand` + `AgentManager.streamAgent`). Runs offline with
// synthetic roster, work accounts, and scripted mock sessions.
// Usage: node test-assistant-continuation-daemon.mjs [@getpaseo/server directory]
import assert from "node:assert/strict";
import { drainTurn } from "./test-assistant-stream.mjs";
import { randomUUID } from "node:crypto";
import { chmod, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { LAUNCHER, NODE, providerIdFor } from "./usage/server/work-accounts.mjs";

const root = process.argv[2] ?? "/opt/paseo/packages/server";
const work = await mkdtemp(path.join(os.tmpdir(), "assistant-continuation-daemon-"));
const binDir = path.join(work, "bin");
const rosterFile = path.join(work, "roster.json");
const accountsFile = path.join(work, "work-accounts.json");
const owner = "a".repeat(64);
const managerKey = "c".repeat(64);
const a = `wa_${"a".repeat(26)}`;
const b = `wa_${"b".repeat(26)}`;
const waA = providerIdFor(a);
const waB = providerIdFor(b);

await mkdir(binDir, { recursive: true });
const buzzStub = path.join(binDir, "buzz");
await writeFile(buzzStub, `#!/bin/sh
set -eu
if [ "$*" = "--format json paseo work-accounts roster" ]; then
  cat ${JSON.stringify(rosterFile)}
  exit 0
fi
exit 1
`, { mode: 0o755 });
await chmod(buzzStub, 0o755);

const geminiLogin = Buffer.from(JSON.stringify({
  auth_method: "consumer",
  id_token_email: "fixture@voltage.cloud",
  token: { access_token: "synthetic-gemini-token" },
})).toString("base64");

await writeFile(accountsFile, JSON.stringify({
  version: 2,
  accounts: [
    { id: a, provider: "gemini", alias: "Gem A", login: geminiLogin },
    { id: b, provider: "claude", alias: "Claude B", token: "sk-ant-oat01-synthetic-claude-b" },
  ],
}));

const writeRoster = (accounts, tiers = [[a], [b]]) => writeFile(rosterFile, JSON.stringify({
  enabled: true,
  pool: { tiers },
  model_policy: {
    default_level: "deep",
    levels: { deep: { gemini: { model: "ten-second-stream" }, claude: { model: "ten-second-stream" } } },
  },
  accounts,
}));

await writeRoster([
  { id: a, provider: "gemini", alias: "Gem A", status: "ready" },
  { id: b, provider: "claude", alias: "Claude B", status: "ready", token: true },
]);

await writeFile(path.join(work, "config.json"), JSON.stringify({
  daemon: {
    buzzManagedAgentProfiles: { version: 1, owner, profiles: [] },
    mcp: { enabled: true, injectIntoAgents: false },
    browserTools: { enabled: false },
    usage: { enabled: false },
  },
  agents: {
    providers: {
      "buzz-assistant": {
        extends: "acp", enabled: true, label: "Personal Assistant",
        command: [NODE, "--version"],
        models: [{ id: "auto", label: "Automatic", isDefault: true }],
        paseoTools: { enabled: false },
      },
      [waA]: {
        extends: "acp", enabled: true, label: "Personal assistant (Gemini · Gem A)",
        command: [NODE, LAUNCHER, a, "gemini"],
        env: { CLAUDE_CODE_OAUTH_TOKEN: "", CODEX_ACCESS_TOKEN: "" },
      },
      [waB]: {
        extends: "claude", enabled: true, label: "Personal assistant (Claude · Claude B)",
        command: [NODE, LAUNCHER, b, "claude"],
        env: { CLAUDE_CODE_OAUTH_TOKEN: "", CODEX_ACCESS_TOKEN: "" },
      },
      claude: { enabled: true },
    },
  },
  features: { dictation: { enabled: false }, voiceMode: { enabled: false }, webUi: { enabled: false } },
}));

// Configure env BEFORE importing patched Paseo modules so assistantRouter binds it.
process.env.HOME = work;
process.env.PASEO_HOME = work;
process.env.PASEO_PASSWORD = "test";
process.env.BUZZ_PASEO_OWNER = owner;
process.env.BUZZ_PRIVATE_KEY = "synthetic";
process.env.BUZZ_RELAY_URL = "wss://example.invalid";
process.env.BUZZ_SANDBOX_MANAGER_PUBKEY = managerKey;
process.env.BUZZ_PASEO_WORK_ACCOUNTS_FILE = accountsFile;
process.env.PATH = `${binDir}:${process.env.PATH}`;

const load = (file) => import(pathToFileURL(path.join(root, "dist/server/server", file)));
const { createPaseoDaemon, loadConfig, createRootLogger } = await load("exports.js");
const { MockLoadTestAgentClient, MockLoadTestAgentSession } = await load("agent/providers/mock-load-test-agent.js");

const logger = createRootLogger({ level: "silent" });
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const textOf = (prompt) => typeof prompt === "string" ? prompt : prompt.map((block) => block.text ?? "").join("\n");

const prompts = { [waA]: [], [waB]: [], claude: [] };
const completed = { [waA]: 0, [waB]: 0, claude: 0 };
const closedProviders = [];

class ScriptedSession extends MockLoadTestAgentSession {
  describePersistence() {
    return { ...super.describePersistence(), provider: this.providerId };
  }
  async startTurn(prompt) {
    const provider = this.providerId;
    const text = textOf(prompt);
    const turnId = randomUUID();
    prompts[provider].push(text);
    void (async () => {
      await sleep(5);
      this.emit({ type: "turn_started", provider, turnId });
      this.emit({ type: "timeline", provider, turnId, item: { type: "assistant_message", text: `${provider} reply`, messageId: randomUUID() } });
      this.emit({ type: "turn_completed", provider, turnId });
      completed[provider] += 1;
    })();
    return { turnId };
  }
  async close() {
    closedProviders.push(this.providerId);
    if (typeof super.close === "function") return super.close();
  }
}

class ScriptedClient extends MockLoadTestAgentClient {
  constructor(providerId) {
    super(logger);
    this.provider = providerId;
    this.providerId = providerId;
  }
  async createSession(config) {
    const session = new ScriptedSession({ config, sessionId: randomUUID(), history: [], logger });
    session.providerId = this.providerId;
    return session;
  }
}

const until = async (label, predicate, timeoutMs = 10_000) => {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await sleep(25);
  }
  throw new Error(`Timed out waiting for ${label}`);
};

let daemon;
try {
  daemon = await createPaseoDaemon({
    ...loadConfig(work),
    paseoHome: work,
    listen: "127.0.0.1:0",
    relay: { enabled: false },
    mcpInjectIntoAgents: false,
    agentClients: {
      [waA]: new ScriptedClient(waA),
      [waB]: new ScriptedClient(waB),
      claude: new ScriptedClient("claude"),
    },
  }, logger, { lazyTerminalWorker: true });
  await daemon.start();
  const { agentManager } = daemon;
  const { host, port } = daemon.getListenTarget();

  const callMcp = async (name, args) => {
    const response = await fetch(`http://${host}:${port}/_internal/mcp/agents`, {
      method: "POST",
      headers: { Authorization: "Bearer test", Accept: "application/json, text/event-stream", "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } }),
      signal: AbortSignal.timeout(10_000),
    });
    const body = await response.text();
    const { result } = JSON.parse(body.split("\n").find((line) => line.startsWith("data: "))?.slice(6) ?? body);
    assert.ok(result && !result.isError, `${name}: ${body.slice(0, 600)}`);
    return result.structuredContent;
  };

  // 1. Launch via real patched createAgentCommand (MCP create_agent -> buzz-assistant).
  const created = await callMcp("create_agent", {
    provider: "buzz-assistant/auto",
    title: "LAB-418 live continuation",
    initialPrompt: "Investigate LAB-418 quota resume",
    cwd: work,
  });
  const agentId = created.agentId;
  await until("initial turn on waA", () => completed[waA] >= 1 && agentManager.getAgent(agentId)?.status !== "running");
  assert.equal(agentManager.getAgent(agentId).provider, waA);
  assert.equal(prompts[waA].length, 1);

  // 2. Confirm exhaustion on waA -> next turn in SAME visible chat continues on waB (cross-provider!).
  await writeRoster([
    { id: a, provider: "gemini", alias: "Gem A", status: "ready", exhausted_until: Math.floor(Date.now() / 1000) + 3600 },
    { id: b, provider: "claude", alias: "Claude B", status: "ready", token: true },
  ]);
  await drainTurn("first B turn", () => agentManager.streamAgent(agentId, "Continue on backup subscription"), waB);
  await until("continuation turn on waB", () => completed[waB] >= 1 && agentManager.getAgent(agentId)?.status !== "running");
  assert.equal(agentManager.getAgent(agentId).provider, waB, "same visible chat moved to waB");
  assert.equal(prompts[waA].length, 1, "original prompt was never replayed on waA");
  assert.equal(prompts[waB].length, 1, "continuation turn ran once on waB");
  assert.match(prompts[waB][0], /\[Personal Assistant Subscription Continuation\]/);
  assert.match(prompts[waB][0], /Continue on backup subscription/);
  assert.equal(completed[waB], 1);
  assert.equal(closedProviders.filter(provider => provider === waA).length, 1, "outgoing session closed once");

  // 3. Subsequent turn on waB does NOT re-inject continuation context.
  await drainTurn("second B turn", () => agentManager.streamAgent(agentId, "Follow-up after switch"), waB);
  await until("second turn on waB", () => completed[waB] >= 2);
  assert.equal(prompts[waB].length, 2);
  assert.equal(prompts[waB][1].includes("[Personal Assistant Subscription Continuation]"), false);

  // 4. Revoked authorization on waB fails closed and never falls back to waA.
  await writeRoster([
    { id: a, provider: "gemini", alias: "Gem A", status: "ready" },
    { id: b, provider: "claude", alias: "Claude B", status: "revoked", token: true },
  ]);
  await assert.rejects(async () => {
    await drainTurn("revoked B turn", () => agentManager.streamAgent(agentId, "Must not fail over on revoke"), waB);
  }, /unavailable/);
  assert.equal(agentManager.getAgent(agentId).provider, waB);

  assert.equal(prompts[waA].length, 1, "revocation cannot replay on A");
  assert.equal(prompts[waB].length, 2, "revocation cannot submit to B");
  assert.equal(completed[waB], 2);

  // 5. Explicit provider chat without buzz.assistant label bypasses router even when roster fails.
  await rm(rosterFile, { force: true });
  const explicit = await agentManager.createAgent({ provider: "claude", cwd: work, title: "Explicit chat" }, randomUUID(), {});
  await drainTurn("explicit bypass", () => agentManager.streamAgent(explicit.id, "Explicit turn"), "claude");
  await until("explicit claude turn", () => completed.claude >= 1);
  assert.equal(prompts.claude.length, 1);

  console.log("PASS: real Paseo 0.22.4 daemon Personal Assistant continuation, revocation guard, and explicit bypass");
} finally {
  await Promise.race([daemon?.stop().catch(() => {}), sleep(5000)]);
  await rm(work, { recursive: true, force: true });
}
process.exit(0);
