// The facts the thread open relies on, checked against the real Paseo server
// package: its import guard, and the records its storage writes.
//
// Usage: node test-import-guard.mjs [@getpaseo/server directory]
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { createSessionRecords } from "./channels/server/session-records.mjs";
import { importId, sessionIdOf } from "./channels/shared/threads.mjs";
import { THREAD_KEY } from "./channels/shared/handoffs.mjs";

const server = path.resolve(process.argv[2] ?? "/usr/local/lib/node_modules/@getpaseo/server");
const load = (file) => import(pathToFileURL(path.join(server, "dist/server/server", file)).href);
const { AgentStorage } = await load("agent/agent-storage.js");
const { importProviderSession } = await load("agent/import-sessions.js");

const PROVIDER = "buzz-threads";
const hex = (n) => n.toString(16).padStart(64, "0");
const logger = { info() {}, warn() {}, error() {}, debug() {}, trace() {}, child() { return logger; } };
const home = await mkdtemp(path.join(tmpdir(), "import-guard-"));

try {
  const agents = path.join(home, "agents");
  const storage = new AgentStorage(agents, logger);
  const handle = (sessionId, plugin) => plugin
    ? { provider: PROVIDER, sessionId: importId(sessionId, true), metadata: { pluginProviderPersistence: { version: 1, data: { sessionId } } } }
    : { provider: PROVIDER, sessionId };
  let next = 0;
  const record = (persistence, extra = {}) => ({
    id: `00000000-0000-4000-8000-${String(++next).padStart(12, "0")}`, provider: PROVIDER, cwd: home, workspaceId: "w",
    createdAt: "2026-01-01T00:00:00.000Z", updatedAt: "2026-01-01T00:00:00.000Z", labels: {}, lastStatus: "closed", persistence, ...extra,
  });
  const live = new Set();
  const manager = {
    getSessionStoreProviders: (provider) => [provider],
    getAgent: (id) => (live.has(id) ? { id } : null),
    async unarchiveSnapshot(id) {
      const stored = await storage.get(id);
      if (!stored?.archivedAt) return false;
      await storage.upsert({ ...stored, archivedAt: null });
      live.add(id);
      return true;
    },
    notifyAgentState() {},
    hasStoredHistory: async () => false,
    getTimeline: async () => [],
    async importProviderSession({ providerHandleId, cwd }) {
      const plugin = providerHandleId.startsWith("plugin:");
      const id = plugin ? JSON.parse(providerHandleId.slice("plugin:".length)).data.sessionId : providerHandleId;
      const created = record(handle(id, plugin), { cwd });
      await new Promise((resolve) => setTimeout(resolve, 10));
      await storage.upsert(created);
      return { id: created.id };
    },
  };
  const workspaceProvisioning = { runInImportWorkspace: async (_, run) => ({ value: await run({ workspaceId: "w" }), createdWorkspace: null }) };
  const dispatch = async (providerHandleId, cwd = home) => (await importProviderSession({
    request: { provider: PROVIDER, providerHandleId, cwd }, agentStorage: storage, agentManager: manager, workspaceProvisioning, logger,
  })).snapshot.id;
  const records = createSessionRecords(agents);

  for (const plugin of [false, true]) {
    const base = plugin ? 100 : 0;
    const id = (n) => importId(hex(base + n), plugin);

    // Concurrent imports of one session serialize: one record, one refusal.
    const both = await Promise.allSettled([dispatch(id(1)), dispatch(id(1))]);
    assert.deepEqual(both.map((result) => result.status).sort(), ["fulfilled", "rejected"]);
    assert.match(both.find((result) => result.reason).reason.message, /Provider session is already imported/);
    assert.equal((await storage.listByProviderSession(PROVIDER, id(1))).length, 1);

    // Any unarchived match refuses, whether by native handle or a previous session.
    await storage.upsert(record({ ...handle(hex(base + 90), plugin), nativeHandle: id(2) }));
    await assert.rejects(dispatch(id(2)), /already imported/);
    await storage.upsert(record(handle(hex(base + 91), plugin), { previousSessions: [handle(hex(base + 3), plugin)] }));
    await assert.rejects(dispatch(id(3)), /already imported/);

    // An archived record of the current handle is revived, only at its cwd and
    // whatever thread it last recorded: the plugin has to check that itself.
    const archived = record(handle(hex(base + 4), plugin), {
      archivedAt: "2026-02-01T00:00:00.000Z", metadata: { [THREAD_KEY]: `buzz://message?channel=c&id=${hex(base + 5)}` },
    });
    await storage.upsert(archived);
    const found = await records([hex(base + 4)], "none");
    assert.deepEqual(found.map((agent) => [agent.id, agent.archivedAt, sessionIdOf(agent.persistence)]),
      [[archived.id, archived.archivedAt, hex(base + 4)]], "the lookup reads what the real storage writes");
    assert.equal(found[0].metadata[THREAD_KEY], archived.metadata[THREAD_KEY]);
    await assert.rejects(dispatch(id(4), path.join(home, "other")), /cwd does not match/);
    assert.equal(await dispatch(id(4)), archived.id);
    assert.equal((await records([hex(base + 4)], "none"))[0].archivedAt, null, "a changed record is read again");

    // An archived previous session is not revived: the import creates another.
    await storage.upsert(record(handle(hex(base + 92), plugin), {
      archivedAt: "2026-02-01T00:00:00.000Z", previousSessions: [handle(hex(base + 6), plugin)],
    }));
    const created = await dispatch(id(6));
    assert.equal((await storage.listByProviderSession(PROVIDER, id(6))).map((row) => row.id).join(), created);
  }
  console.log("import guard: ok");
} finally {
  await rm(home, { recursive: true, force: true });
}
