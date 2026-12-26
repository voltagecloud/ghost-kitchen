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

test("LAB-486: concurrent delete fence blocks uncommitted continuation on both successful removal and abandoned deletion", async t => {
  for (const outcome of ["remove", "abandon-pre-persist", "abandon-during-persist"]) {
    const home = await mkdtemp(path.join(os.tmpdir(), "assistant-delete-fence-"));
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
      readHistory: async () => ({ entries: [{ type: "user_message", text: "Verify delete fence" }] }),
    });
    const router = newRouter();
    const request = await router.create({
      kind: "session", agentId: id, config: { provider: "buzz-assistant", cwd: home },
    }, async input => input);
    const oldSession = { closed: false, prompts: [], close() { this.closed = true; }, async startTurn(p) { this.prompts.push(p); } };
    const agent = {
      id, cwd: home, workspaceId: "wks_synthetic", config: request.config, labels: request.labels,
      provider: "claude", session: oldSession, persistence: { provider: "claude", sessionId: "orig-claude" },
      lifecycle: "idle", createdAt: new Date(), updatedAt: new Date(), attention: { requiresAttention: false },
      pendingPermissions: new Map(), inFlightPermissionResponses: new Set(),
      bufferedPermissionResolutions: new Map(), controls: [], metadata: {},
    };
    const replacementPrompts = [];
    let replacementClosed = false;
    const enteredCreate = Promise.withResolvers();
    const releaseCreate = Promise.withResolvers();
    const capabilities = { supportsMcpServers: true, supportsHttpMcpServers: true };
    const client = {
      provider: "codex", capabilities,
      async createSession() {
        enteredCreate.resolve();
        await releaseCreate.promise;
        return {
          capabilities, subscribe() { return () => {}; },
          describePersistence: () => ({ provider: "codex", sessionId }),
          async startTurn(prompt) { replacementPrompts.push(prompt); },
          async close() { replacementClosed = true; },
        };
      },
    };
    const registry = storage();
    const manager = Object.assign(Object.create(AgentManager.prototype), {
      registry, logger, agents: new Map([[id, agent]]), launchingAgents: new Set(),
      clients: new Map([["codex", client]]), requireAgent: () => agent,
      normalizeConfig: async config => config, requireEnabledProvider() {},
      requireProviderAvailableForSession: async () => {}, requireClient: () => client,
      requireAvailableClient: async () => client, appendSystemPrompt: "",
      paseoToolsEnabled: true, paseoToolPolicies: new Map(), resolvePaseoToolPolicy: () => ({ enabled: true }),
      paseoToolCatalogFactory: null, hasActiveVoiceTools: () => false,
      mcpBaseUrl: "http://127.0.0.1:1/mcp", mcpTokenRegistry: new AgentMcpTokenRegistry(),
      pluginSessions: {
        async openSession() { return { env: {}, mcpServers: {} }; },
        sessionLaunched() {}, sessionLaunchFailed() {},
      },
    });
    await manager.persistSnapshot(agent);
    assert.equal((await storage().get(id))?.provider, "claude");

    // Start staged switch and pause during createSession.
    depleted = true;
    const pendingSwitch = router.prepareTurn(manager, agent);
    await enteredCreate.promise;

    if (outcome === "abandon-during-persist") {
      // Simulate beginDelete arriving AFTER pre-persist check, right while persistSnapshot queues into AgentStorage
      // so AgentStorage.queueRecordMutation silently skips writing (and then abandonDelete runs after history failure).
      const origApply = registry.applySnapshot.bind(registry);
      registry.applySnapshot = async (...args) => {
        registry.beginDelete(id);
        const res = await origApply(...args);
        registry.abandonDelete(id);
        return res;
      };
    } else {
      registry.beginDelete(id);
    }

    releaseCreate.resolve();
    await assert.rejects(
      pendingSwitch,
      outcome === "abandon-during-persist"
        ? /did not commit to agent storage/
        : /being deleted/,
      `${outcome}: switch must fail closed when delete fence blocks persistence`,
    );
    assert.equal(replacementClosed, true, `${outcome}: uncommitted replacement session must be closed`);
    assert.deepEqual(replacementPrompts, [], `${outcome}: uncommitted replacement must never receive a prompt`);
    assert.equal(agent.provider, "claude", `${outcome}: in-memory binding must not flip to uncommitted replacement`);
    assert.equal(agent.session, oldSession);
    assert.equal(oldSession.closed, false);

    if (outcome === "remove") {
      await registry.remove(id);
      assert.equal(await storage().get(id), null, "deleted agent must never be recreated on disk");
    } else {
      if (outcome === "abandon-pre-persist") registry.abandonDelete(id);
      const reopened = await storage().get(id);
      assert.equal(reopened?.provider, "claude", `${outcome}: disk still holds original provider after abandoned delete`);
      assert.equal(reopened?.persistence?.sessionId, "orig-claude");
      // Resuming on a fresh router when claude recovers keeps original binding with zero replayed turns.
      depleted = false;
      const resumedSession = { prompts: [], async startTurn(p) { this.prompts.push(p); } };
      const resumed = { ...reopened, session: resumedSession };
      const res = await newRouter().prepareTurn(manager, resumed);
      assert.equal(res.action, "keep");
      assert.deepEqual(resumedSession.prompts, []);
    }
  }
});

test("LAB-486: uncertain post-commit persistSnapshot fences background emitState writes until restart", async t => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-uncertain-bg-"));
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
    readHistory: async () => ({ entries: [{ type: "user_message", text: "Preserve committed codex binding" }] }),
  });
  const router = newRouter();
  const request = await router.create({
    kind: "session", agentId: id, config: { provider: "buzz-assistant", cwd: home },
  }, async input => input);
  const agent = {
    id, cwd: home, workspaceId: "wks_synthetic", config: request.config, labels: request.labels,
    provider: "claude", session: { close() {} }, persistence: { provider: "claude", sessionId: "orig-claude" },
    lifecycle: "idle", createdAt: new Date(), updatedAt: new Date(), attention: { requiresAttention: false },
    pendingPermissions: new Map(), inFlightPermissionResponses: new Set(),
    bufferedPermissionResolutions: new Map(), controls: [], metadata: {},
  };
  const capabilities = { supportsMcpServers: true, supportsHttpMcpServers: true };
  const client = {
    provider: "codex", capabilities,
    async createSession() {
      return {
        capabilities, subscribe() { return () => {}; },
        describePersistence: () => ({ provider: "codex", sessionId }),
        async startTurn() {}, async close() {},
      };
    },
  };
  const bgErrors = [];
  const testLogger = {
    ...logger,
    child() { return this; },
    error(payload, msg) { bgErrors.push({ payload, msg }); },
  };
  const registry = storage();
  const manager = Object.assign(Object.create(AgentManager.prototype), {
    registry, logger: testLogger, agents: new Map([[id, agent]]), launchingAgents: new Set(),
    previousStatuses: new Map(), backgroundTasks: new Set(), agentRegistrationTasks: new Set(),
    agentStreamCoalescer: { flushAll() {} },
    subscribers: new Set(), clients: new Map([["codex", client]]), requireAgent: () => agent,
    normalizeConfig: async config => config, requireEnabledProvider() {},
    requireProviderAvailableForSession: async () => {}, requireClient: () => client,
    requireAvailableClient: async () => client, appendSystemPrompt: "",
    paseoToolsEnabled: true, paseoToolPolicies: new Map(), resolvePaseoToolPolicy: () => ({ enabled: true }),
    paseoToolCatalogFactory: null, hasActiveVoiceTools: () => false,
    mcpBaseUrl: "http://127.0.0.1:1/mcp", mcpTokenRegistry: new AgentMcpTokenRegistry(),
    broadcastAgentAttention() {}, dispatch() {},
    pluginSessions: {
      async openSession() { return { env: {}, mcpServers: {} }; },
      sessionLaunched() {}, sessionLaunchFailed() {},
    },
  });
  await manager.persistSnapshot(agent);
  assert.equal((await storage().get(id))?.provider, "claude");

  // Suspend replacement persistence, enqueue stale background + direct writes while suspended,
  // then commit codex to disk and throw as an ambiguous post-commit failure.
  const origPersist = AgentManager.prototype.persistSnapshot;
  const enteredPersist = Promise.withResolvers();
  const releasePersist = Promise.withResolvers();
  let injected = false;
  manager.persistSnapshot = async function (target, options) {
    if (!injected && target.provider === "codex") {
      injected = true;
      enteredPersist.resolve();
      await releasePersist.promise;
      await origPersist.call(this, target, options);
      throw new Error("ambiguous post-commit persistence error");
    }
    return origPersist.call(this, target, options);
  };
  depleted = true;
  const pendingSwitch = router.prepareTurn(manager, agent);
  await enteredPersist.promise;

  // Concurrent stale writes attempted while replacement persistence is suspended MUST be blocked before queueing.
  manager.emitState(agent);
  await assert.rejects(registry.applySnapshot(agent), /persistence is in progress; refusing stale snapshot write/);

  releasePersist.resolve();
  await assert.rejects(pendingSwitch, /ambiguous post-commit persistence error/);
  assert.equal(agent.provider, "claude", "in-memory agent remains on stale provider after uncertain throw");

  // Simulate finalizeForegroundTurn emitting error state and scheduling background persist with stale agent.
  agent.lifecycle = "error";
  agent.lastError = "ambiguous post-commit persistence error";
  manager.emitState(agent);
  await manager.flush();
  assert.ok(bgErrors.some(e => /in progress; refusing stale snapshot write/i.test(String(e.payload?.err?.message ?? ""))),
    "in-flight stale emitState snapshot write must be blocked before queueing");
  assert.ok(bgErrors.some(e => /persistence is uncertain; refusing stale snapshot write/i.test(String(e.payload?.err?.message ?? ""))),
    "post-failure emitState snapshot write must be blocked by fence");
  await assert.rejects(registry.applySnapshot(agent), /persistence is uncertain; refusing stale snapshot write/);

  // In-process retry must fail closed without collapsing the journal.
  depleted = false;
  await assert.rejects(router.prepareTurn(manager, agent), /binding persistence is uncertain/);

  // Disk MUST still hold durable codex (not overwritten by stale claude) and restart recovers its context.
  const reopened = await storage().get(id);
  assert.equal(reopened?.provider, "codex");
  assert.equal(reopened?.persistence?.sessionId, sessionId);
  const sent = [];
  const resumed = { ...reopened, session: { async startTurn(p) { sent.push(p); } } };
  await newRouter().prepareTurn(manager, resumed);
  await resumed.session.startTurn("verify-after-restart");
  assert.equal(sent.length, 1);
  assert.match(sent[0], /Preserve committed codex binding/);
});
