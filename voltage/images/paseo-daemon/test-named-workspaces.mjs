// Exercise the catalog in the packaged Paseo server, including its input schema.
import assert from "node:assert/strict";
import { createPaseoToolCatalog } from "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/tools/paseo-tools.js";

import { createPersistedProjectRecord, createPersistedWorkspaceRecord } from "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/workspace-registry.js";

const timestamp = "2026-01-01T00:00:00Z";
const project = createPersistedProjectRecord({
  projectId: "payments", kind: "non_git", rootPath: "/home/paseo/workspaces/payments-review",
  displayName: "payments-review", customName: "Payments Review", createdAt: timestamp, updatedAt: timestamp,
});
const routingWorkspace = createPersistedWorkspaceRecord({
  workspaceId: "five", projectId: project.projectId, cwd: project.rootPath, kind: "directory", displayName: "payments-review",
  createdAt: timestamp, updatedAt: timestamp,
});
const rows = [
  ["one", "Builder", "team", false, null],
  ["two", "Reviewer", "team", false, null],
  ["three", "Builder", "other", true, null],
  ["four", "Builder", "old", false, "2026-01-01"],
].map(([workspaceId, title, slug, background, archivedAt]) => ({
  workspaceId, title, cwd: "/home/paseo/workspaces/" + slug, background, archivedAt, kind: "local", projectId: slug,
}));
rows.push(routingWorkspace);
const catalog = await createPaseoToolCatalog({
  logger: { child() { return this; } },
  agentManager: { listAgents: () => [] },
  agentStorage: { list: async () => [], listByWorkspaces: async () => [], lastUserMessageAtByWorkspace: async () => new Map() },
  projectRegistry: { list: async () => [project], get: async (id) => (id === project.projectId ? project : null) },
  workspaceRegistry: { listActive: async () => rows },
});
async function ids(args) {
  const reply = await catalog.executeTool("list_workspaces", args);
  return reply.structuredContent.workspaces.map((workspace) => workspace.workspaceId);
}
assert.deepEqual((await ids({})).sort(), ["five", "one", "two"]);
assert.deepEqual(await ids({ name: "Builder" }), ["one"]);
assert.deepEqual((await ids({ name: "team" })).sort(), ["one", "two"]);
assert.deepEqual(await ids({ name: "unknown" }), []);
assert.deepEqual((await ids({ name: "Builder", includeBackground: true })).sort(), ["one", "three"]);
assert.equal(routingWorkspace.title, null);
assert.deepEqual(await ids({ name: "Payments Review" }), ["five"]);
project.customName = "Payments QA";
assert.deepEqual(await ids({ name: "Payments Review" }), []);
assert.deepEqual(await ids({ name: "Payments QA" }), ["five"]);
assert.deepEqual(await ids({ name: "payments-review" }), ["five"]);
