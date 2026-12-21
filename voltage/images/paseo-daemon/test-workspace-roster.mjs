import assert from "node:assert/strict";
import test from "node:test";
import { buzzProviders } from "./providers.mjs";
import { registerWorkspaceRoster, workspaceWorkers } from "./channels/server/workspace-roster.mjs";

const owner = "a".repeat(64);
const channel = "11111111-2222-4333-8444-555555555555";
const workers = ["Ari", "Bo", "Cam", "Dee", "Robin", "Robin West"].map((label, i) =>
  ({ id: "team-" + i, label, agent: String(i).repeat(64), notes: "x".repeat(100_000) }));
const members = (directory, agents) => JSON.stringify({ directory, channel,
  agents: agents.map(({ agent }) => ({ pubkey: agent, name: "untrusted relay name" })) });
const request = { provider: "codex", purpose: "interactive", cwd: "/home/test/workspaces/business",
  tools: [{ name: "existing" }], appendSystemPrompt: ["Keep team limits."] };

function bindings(roster) {
  return { roster, providers: buzzProviders(roster, owner, []) };
}

function hook(cli, entries = workers, read = async () => bindings(entries)) {
  const server = { addHook(name, callback) { assert.equal(name, "agent.open.before"); return callback; } };
  return registerWorkspaceRoster(server, { home: "/home/test", owner, cli, read });
}

test("an engineering roster does not shadow verified business workers on open or resume", async () => {
  const calls = [];
  const open = hook(async (args, timeout) => {
    calls.push(args);
    assert.equal(timeout, 2500);
    const directory = args.at(-1);
    return { code: 0, stdout: members(directory, directory === "engineering" ? workers.slice(0, 4) : workers.slice(4)) };
  });
  const engineering = await open({ request: { ...request, cwd: "/home/test/workspaces/engineering" } });
  assert.match(engineering.appendSystemPrompt.at(-1), /"Ari","Bo","Cam","Dee"/);
  assert.doesNotMatch(engineering.appendSystemPrompt.at(-1), /Robin/);
  for (const provider of ["codex", "claude", "wa-" + "a".repeat(26)]) {
    const result = await open({ request: { ...request, provider, reason: "resume" } });
    const prompt = result.appendSystemPrompt.at(-1);
    assert.match(prompt, /business.*"Robin","Robin West"/);
    assert.doesNotMatch(prompt, /Ari|untrusted|xxxx/);
    assert.ok(prompt.length < 1024);
    assert.equal(result.appendSystemPrompt[0], "Keep team limits.");
    assert.deepEqual(result.tools, request.tools);
    assert.deepEqual(calls.at(-1), ["paseo", "workspace", "workers", "--owner", owner, "--directory", "business"]);
  }
  assert.equal(calls.length, 4);
  assert.equal(request.appendSystemPrompt.length, 1);
});

test("a failed or stale read leaves membership unverified and never reuses a previous list", async () => {
  for (const read of [async () => ({ code: -1 }), async () => { throw new Error("private detail"); },
    async () => ({ code: 0, stdout: members("engineering", workers) })]) {
    const prompt = (await hook(read)({ request })).appendSystemPrompt.at(-1);
    assert.match(prompt, /unverified.*workspace_workers/);
    assert.doesNotMatch(prompt, /Ari|Robin|private detail/);
  }
});

test("shared channels, other directories, history, background and worker opens do not read a roster", async () => {
  let calls = 0;
  const open = hook(() => { calls++; });
  for (const edit of [{ cwd: "/home/test/workspaces/@" + channel }, { cwd: "/other/workspaces/business" },
    { cwd: "/home/test/workspaces/business/src" }, { purpose: "history" }, { background: true },
    { provider: "buzz-threads" }, { provider: "team-0" }, { capabilities: { appendSystemPrompt: false } }]) {
    assert.equal(await open({ request: { ...request, ...edit } }), undefined);
  }
  assert.equal(calls, 0);
});

test("unsafe labels stay out of the prompt and oversized profiles are never clipped into a false unique match", async () => {
  const agents = [{ ...workers[0], label: "new\ncommand" }];
  const stdout = members("business", agents);
  const result = await hook(async () => ({ code: 0, stdout }), agents)({ request });
  assert.doesNotMatch(result.appendSystemPrompt.at(-1), /command/);
  await assert.rejects(workspaceWorkers(stdout, ["business"], owner, async () =>
    bindings([{ ...workers[0], label: "x".repeat(9000) }])), /more specific name/);
});

test("a failed reload cannot send a lookup to a reassigned provider ID", async () => {
  const roster = [workers[4], workers[5]];
  const stdout = members("business", roster);
  for (const edit of [
    { agent: workers[4].agent }, { channel }, { label: "Stale" }, { id: "stale" },
  ]) {
    const providers = buzzProviders([roster[0], { ...roster[1], ...edit }], owner, []);
    const read = async () => ({ roster, providers });
    await assert.rejects(workspaceWorkers(stdout, ["business", "Robin West"], owner, read), /Could not verify/);
    const result = await hook(async () => ({ code: 0, stdout }), roster, read)({ request });
    assert.match(result.appendSystemPrompt.at(-1), /unverified/);
    assert.doesNotMatch(result.appendSystemPrompt.at(-1), /Robin/);
  }
  await assert.rejects(workspaceWorkers(stdout, ["business"], "b".repeat(64), async () => bindings(roster)), /Could not verify/);
});
