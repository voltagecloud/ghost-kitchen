// Exercise the installed manager's launch, permission and persistence paths.
// Only provider clients, account state and plugin responses are synthetic.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { createRouter, PIN } from "./assistant-routing.mjs";

const load = file => import(pathToFileURL(path.join(process.argv[2], "dist/server/server/agent", file)));
const { AgentManager } = await load("agent-manager.js");
const { AgentStorage } = await load("agent-storage.js");
const { AgentMcpTokenRegistry } = await load("mcp-token-registry.js");
const logger = { child() { return this; }, trace() {}, debug() {}, info() {}, warn() {}, error() {} };

async function switched(t) {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-storage-"));
  t.after(() => rm(home, { recursive: true, force: true }));
  const storage = () => new AgentStorage(path.join(home, "agents"), logger);
  const id = randomUUID(), sessionId = randomUUID();
  let depleted = false;
  const newRouter = () => createRouter({
    paseoHome: home,
    snapshot: async () => ({
      owner: "a".repeat(64), mounted: [],
      providers: { claude: { enabled: true }, codex: { enabled: true } },
      roster: { enabled: true, accounts: [], pool: { tiers: [] } },
    }),
    usage: async ({ provider }) => depleted && provider === "claude"
      ? { status: "available", windows: [{ usedPct: 100 }] } : null,
    readHistory: async () => ({ entries: [{ type: "user_message", text: "Inspect the ledger" }] }),
  });
  const router = newRouter();
  const request = await router.create({
    kind: "session", agentId: id, config: { provider: "buzz-assistant", cwd: home },
  }, async input => input);
  assert.equal(request.config.provider, "claude");
  const agent = {
    id, cwd: home, workspaceId: "wks_synthetic", config: request.config, labels: request.labels,
    provider: "claude", session: { close() {} }, persistence: null, lifecycle: "idle",
    createdAt: new Date(), updatedAt: new Date(), attention: { requiresAttention: false },
    pendingPermissions: new Map([["old", { title: "Write ledger" }]]),
    inFlightPermissionResponses: new Set(), bufferedPermissionResolutions: new Map(),
    launchEnv: { OLD_GRANT: "must not survive" }, controls: [], metadata: {},
  };
  const sent = [], replies = [], opened = [], launched = [];
  const capabilities = { supportsMcpServers: true, supportsHttpMcpServers: true };
  const client = {
    provider: "codex", capabilities,
    async createSession(config, context) {
      opened.push({ config, context });
      return {
        capabilities, subscribe() { return () => {}; },
        describePersistence: () => ({ provider: "codex", sessionId, metadata: { mcpServers: config.mcpServers } }),
        async startTurn(prompt) { sent.push(prompt); },
        async respondToPermission(key) { replies.push(key); throw new Error("forwarded"); },
      };
    },
  };
  const manager = Object.assign(Object.create(AgentManager.prototype), {
    registry: storage(), logger, agents: new Map([[id, agent]]), launchingAgents: new Set(),
    clients: new Map([["codex", client]]), requireAgent: () => agent,
    normalizeConfig: async config => config, requireEnabledProvider() {},
    requireProviderAvailableForSession: async () => {}, requireClient: () => client,
    requireAvailableClient: async () => client, appendSystemPrompt: "",
    paseoToolsEnabled: true, paseoToolPolicies: new Map(), resolvePaseoToolPolicy: () => ({ enabled: true }),
    paseoToolCatalogFactory: null, hasActiveVoiceTools: () => false,
    mcpBaseUrl: "http://127.0.0.1:1/mcp", mcpTokenRegistry: new AgentMcpTokenRegistry(),
    pluginSessions: {
      async openSession(input) {
        assert.equal(input.agentId, id);
        assert.equal(input.provider, "codex");
        assert.equal(input.env.OLD_GRANT, undefined);
        return { env: {}, mcpServers: { scoped: { type: "http", url: "http://127.0.0.1:1/plugin" } } };
      },
      sessionLaunched: key => launched.push(key), sessionLaunchFailed() {},
    },
  });
  await manager.persistSnapshot(agent);
  assert.equal((await storage().get(id))?.provider, "claude");
  depleted = true;
  await router.prepareTurn(manager, agent);
  return { manager, agent, newRouter, storage, sessionId, sent, replies, opened, launched };
}

test("review: real AgentStorage reopens switched chat before first submit", async t => {
  const { manager, agent, newRouter, storage, sessionId, sent } = await switched(t);
  const chat = await storage().get(agent.id);
  assert.equal(chat?.provider, "codex");
  assert.equal((await manager.registry.get(agent.id)).persistence.sessionId, sessionId);
  assert.equal(chat.persistence.sessionId, sessionId);
  assert.equal(chat.persistence.metadata.cwd, agent.cwd);
  assert.equal(chat.persistence.metadata.mcpServers, undefined);
  assert.equal(chat.launchEnv, undefined);
  assert.equal(chat.labels[PIN], agent.labels[PIN]);
  assert.deepEqual(sent, []);
  const resumed = { ...chat, session: { async startTurn(prompt) { sent.push(prompt); } } };
  await newRouter().prepareTurn(manager, resumed);
  await resumed.session.startTurn("check");
  assert.equal(sent.length, 1);
  assert.match(sent[0], /Inspect the ledger/);
});

test("review: manager supplies scoped plugin and HTTP tools to the replacement", async t => {
  const { agent, manager, opened, launched } = await switched(t);
  const [{ config, context }] = opened;
  assert.equal(context?.agentId, agent.id);
  assert.equal(context.env.PASEO_AGENT_ID, agent.id);
  assert.equal(context.env.PASEO_WORKSPACE_ID, agent.workspaceId);
  assert.equal(config.mcpServers.scoped.url, "http://127.0.0.1:1/plugin");
  const token = config.mcpServers.paseo.headers.Authorization.replace(/^Bearer /, "");
  assert.equal(manager.mcpTokenRegistry.resolve(token), agent.id);
  assert.equal(agent.config.mcpServers, undefined);
  assert.deepEqual(launched, [agent.id]);
});

test("review: manager rejects late approval without forwarding it", async t => {
  const { manager, agent, replies } = await switched(t);
  await assert.rejects(manager.respondToPermission(agent.id, "old", { behavior: "allow" }), /no longer pending/);
  assert.deepEqual(replies, []);
});
