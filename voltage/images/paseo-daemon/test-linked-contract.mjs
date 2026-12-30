// order-up.linked-read.v1 (docs/orderup/README.md) against the daemon producer.
// The publisher is a stand-in: nothing in production writes a grant file yet.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { createLinkedRuns } from "./channels/server/linked-runs.mjs";

const fixtures = JSON.parse(await readFile(new URL("../../../docs/orderup/linked-read.v1.json", import.meta.url), "utf8"));
const { request } = fixtures;
const logbook = "https://logbook.example.invalid";
const scope = { parentId: "parent", channel: request.channel, root: request.root, generation: 0 };

function publish(response) {
  if (response.version !== 1 || response.status !== "bound") return [];
  const { run, handoffId, channel, root, goal, blocker, outcome, decision, prUrl, review, open } = response;
  return [{ parentId: scope.parentId, childId: "child", channel, root, handoffId, ...run, goal, open: open === true,
    blocker, outcome, decision, prUrl, review }];
}

function read(response, run = response.run) {
  const grant = JSON.stringify({ version: 1, viewer: request.viewer, expiresAt: Date.now() + 60000, links: publish(response) });
  return createLinkedRuns({
    owner: request.viewer,
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_AUTHENTICATED_LOGBOOK_ORIGIN: logbook },
    read: async () => grant,
    feed: { current: () => ({ viewer: request.viewer, status: "live", refreshedAt: Date.now(), marker: { epoch: "e" },
      channels: [{ channel: request.channel, canPost: true }] }) },
    cli: async (args) => ({ code: 0, stdout: JSON.stringify({ allowed: true, owner: request.viewer,
      channel: request.channel, request: args.at(-1).slice("--request=".length) }) }),
    speakers: { freshScope: async () => ({ channel: request.channel, root: request.root }) },
    request: async () => Response.json({ run: { id: run.runId, stage: run.stage, attempt: run.attempt, updated: run.updated } }),
  })(scope);
}

test("the request names one handoff for one viewer, never a run", () => {
  assert.equal(fixtures.contract, "order-up.linked-read.v1");
  assert.deepEqual(Object.keys(request).sort(), ["channel", "handoffId", "root", "version", "viewer"]);
});

for (const { name, response, expect } of fixtures.cases) {
  test(name, async () => {
    const result = await read(response);
    const [binding] = result.bindings;
    const [snapshot] = result.snapshots;
    assert.equal(snapshot.state, expect.state);
    assert.deepEqual(snapshot.decision, expect.decision ? response.decision : null);
    assert.equal(binding.prUrl, expect.prUrl);
    assert.deepEqual(binding.review, expect.review ? response.review : null);
    assert.equal(response.open, expect.open);
    assert.equal(binding.openOrigin, expect.open ? logbook : undefined);
    assert.deepEqual(snapshot.allowedActions, expect.open ? ["status", "open"] : ["status"]);
    assert.equal(snapshot.runLink, expect.open ? logbook + "/runs/" + response.run.runId : null);
    // A response that no longer matches the native run is withheld whole.
    assert.deepEqual((await read(response, { ...response.run, updated: "2030-01-01T00:00:00Z" })).bindings, []);
  });
}

test("the fixtures cover a viewer who may open the run and one who may not", () => {
  assert.deepEqual([...new Set(fixtures.cases.map(({ response }) => response.open))].sort(), [false, true]);
});

test("an unavailable or unknown-version answer publishes nothing", async () => {
  assert.equal(await read(fixtures.unavailable, {}), null);
  assert.equal(await read({ ...fixtures.cases[0].response, version: 2 }), null);
});
