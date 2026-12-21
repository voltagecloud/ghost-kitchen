// Exercise the shipped request handler, draft coalescing and idle sweep.
import assert from "node:assert/strict";
import { Session } from "/opt/paseo/packages/server/dist/server/server/session.js";
import { AgentManager } from "/opt/paseo/packages/server/dist/server/server/agent/agent-manager.js";
import { createIdleRuntimeCleanup } from "/opt/paseo/packages/server/dist/server/server/agent/idle-runtime-cleanup/index.js";

const logger = { debug() {}, info() {}, warn() {}, error() {} };
const command = { name: "fixture", description: "test", argumentHint: "", kind: "command" };
const live = { session: { listCommands: async () => [{ ...command, name: "live" }] } };
const launches = [];
let closed = 0;
const manager = Object.assign(Object.create(AgentManager.prototype), {
  draftCommandsInFlight: new Map(),
  waitForAgentClose: async () => {},
  getAgent: id => id === "live" ? live : null,
  normalizeConfig: async config => config,
  requireProviderAvailableForSession: async () => {},
  clients: new Map(["codex", "claude"].map(provider => [provider, {
    async createSession(config) {
      launches.push(config);
      return {
        async listCommands() {
          if (config.model === "error") throw new Error("discovery failed");
          return [command, command];
        },
        async close() { closed++; },
      };
    },
  }])),
});
async function list(agentId, provider = "codex", model = "test", cwd = "/tmp") {
  const record = {
    id: agentId, provider, cwd, config: { model, mcpServers: { private: {} } },
    persistence: { sessionId: agentId }, archivedAt: agentId === "archived" ? "yesterday" : null,
  };
  const responses = [];
  await Session.prototype.handleListCommandsRequest.call({
    agentManager: manager, agentStorage: { get: async () => record },
    sessionLogger: logger, emit: message => responses.push(message),
  }, { agentId, requestId: agentId });
  assert.equal(responses.length, 1);
  assert.equal(responses[0].payload.agentId, agentId);
  return responses[0].payload;
}
const results = await Promise.all([
  ...Array.from({ length: 6 }, (_, i) => list(String(i))),
  list("claude", "claude"), list("other", "codex", "other"),
]);
for (const result of results) {
  assert.equal(result.error, null);
  assert.deepEqual(result.commands, [command]);
}
assert.equal(launches.length, 3);
assert.equal(closed, 3);
for (const config of launches) {
  assert.equal(config.mcpServers, undefined);
  assert.equal(config.persistence, undefined);
}
assert.deepEqual((await list("again", "codex", "other")).commands, [command]);
assert.equal(launches.length, 3);
assert.match((await list("failure", "codex", "error")).error, /discovery failed/);
assert.equal(closed, 4);
assert.match((await list("retry", "codex", "error")).error, /discovery failed/);
assert.equal(closed, 5);
assert.equal((await list("live")).commands[0].name, "live");
assert.deepEqual((await list("archived")).commands, []);
assert.equal(launches.length, 5);

// The short cache belongs to the concrete provider client and draft config.
assert.deepEqual((await list("one", "claude")).commands, [command]);
assert.equal(launches.length, 5);
await list("elsewhere", "claude", "test", "/other");
assert.equal(launches.length, 6);
manager.clients.set("claude", { ...manager.clients.get("claude") });
await list("replaced", "claude", "test", "/other");
assert.equal(launches.length, 7);
const realNow = Date.now;
try {
  Date.now = () => realNow() + 31_000;
  await list("stale", "claude", "test", "/other");
  assert.equal(launches.length, 8);
} finally {
  Date.now = realNow;
}
assert.equal(launches.length, closed);

// Swap providers while the old discovery is still running. Even two
// identical drafts must not share the first client's pending promise.
const started = Promise.withResolvers();
const release = Promise.withResolvers();
manager.clients.set("codex", {
  async listCommands() {
    started.resolve();
    await release.promise;
    return [{ ...command, name: "old" }];
  },
});
const first = list("before");
await started.promise;
manager.clients.set("codex", { listCommands: async () => [{ ...command, name: "new" }] });
const second = list("after");
await new Promise(resolve => setImmediate(resolve));
release.resolve();
assert.equal((await first).commands[0].name, "old");
assert.equal((await second).commands[0].name, "new");
assert.equal((await list("cached")).commands[0].name, "new");

const minute = 60_000;
let now = 5 * minute - 1;
let busy = true;
const candidate = (agentId, provider, overrides = {}) => {
  const agent = {
    id: agentId, provider, session: {}, persistence: { sessionId: agentId },
    owner: agentId === "owned" ? { kind: "daemon" } : undefined,
    updatedAt: new Date(0),
  };
  const [runtime] = AgentManager.prototype.getRuntimeCleanupCandidates.call({
    registry: {}, agents: new Map([[agentId, agent]]), runtimeCleanupIdentities: new WeakMap(),
  });
  return {
    ...runtime, lastActivityAt: 0,
    isEligible: () => true, canStopRuntime: async () => true,
    closeIfEligible: async revalidate => revalidate(), ...overrides,
  };
};
const runtimes = [
  candidate("cold", "codex"), candidate("other", "claude"),
  candidate("owned", "codex"), candidate("bridge", "buzz-threads"), candidate("new", "codex", { sessionId: null }),
  candidate("running", "claude", { isEligible: () => false }),
  candidate("waiting", "codex"), candidate("parent", "codex"),
  candidate("child", "codex", { parentAgentId: "parent", canStopRuntime: async () => !busy }),
];
const cleanup = createIdleRuntimeCleanup({
  enabled: true, logger, now: () => now, runtimes: () => runtimes,
  isProtected: id => id === "waiting",
});
async function sweep() {
  const { failures, collected } = await cleanup.sweep();
  assert.deepEqual(failures, []);
  const ids = collected.map(item => item.agentId);
  for (const id of ids) runtimes.splice(runtimes.findIndex(r => r.agentId === id), 1);
  return ids;
}
assert.deepEqual(await sweep(), []);
now++;
assert.deepEqual(await sweep(), ["cold", "other"]);
busy = false;
now += minute;
assert.deepEqual(await sweep(), []);
now += 5 * minute;
assert.deepEqual(await sweep(), ["parent", "child"]);
now = 60 * minute;
assert.deepEqual(await sweep(), ["owned", "bridge"]);
await cleanup.close();
console.log("Hosted native runtime policy passed");
