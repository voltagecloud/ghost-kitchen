import assert from "node:assert/strict";
import test from "node:test";
import { buzzProviders } from "./providers.mjs";
import { createPicker, isPicker } from "./channels/server/picker.mjs";

const owner = "a".repeat(64);
const channel = "11111111-2222-4333-8444-555555555555";
const home = "/home/fixture";
const cwd = home + "/workspaces/docs";
const shared = home + "/workspaces/@" + channel;
const alpha = { id: "first", label: "Ada", agent: "1".repeat(64) };
const beta = { id: "second", label: "Bo", agent: "2".repeat(64) };

function fixture(roster = [alpha, beta]) {
  const state = {
    roster, providers: buzzProviders(roster, owner, []),
    channel, denied: false,
    clients: new Map(roster.map(({ id }) => [id, {}])),
    agents: roster.map(({ agent }) => ({ pubkey: agent, name: "untrusted" })),
  };
  const picker = createPicker({
    env: { HOME: home, BUZZ_PASEO_OWNER: owner },
    exec: async (program, args) => {
      assert.equal(program, "buzz");
      const json = value => ({ code: 0, stdout: JSON.stringify(value) });
      const directory = args.at(-1);
      assert.deepEqual(args, ["paseo", "workspace", "workers", "--owner", owner, "--directory", directory]);
      if (state.denied) return { code: 1 };
      return json({ directory, channel: state.channel, agents: state.agents });
    },
    read: async () => state,
  });
  return {
    state, picker,
    async models(path = cwd) {
      const { records } = await picker.snapshot(path);
      assert.equal(records.length, 1);
      const { entry } = records[0];
      assert.ok(isPicker(entry.provider));
      if (path === cwd || path === shared) state.provider = entry.provider;
      assert.equal(entry.models[0].isDefault, true);
      return entry.models;
    },
    resolve: (model, path = cwd) => picker.resolve({
      kind: "session", initialPrompt: "First message", env: { old: true },
      config: { provider: state.provider, cwd: path, model, providerOptions: { stale: true } },
    }, state),
  };
}

test("the catalog exposes only display names and opaque choices, independent of account changes", async () => {
  const { state, models, resolve, picker } = fixture();
  const original = await models();
  assert.deepEqual(original.map(row => row.label), ["Personal Assistant", "Ada", "Bo"]);
  assert.deepEqual(original.map(row => row.description ?? row.id), ["", "", ""]);
  assert.deepEqual((await models(home)).map(row => row.label), ["Personal Assistant"]);
  state.providers["wa-" + "q".repeat(26)] = { label: "Secret alias", models: ["Private model"] };
  assert.deepEqual(await models(), original);
  assert.doesNotMatch(JSON.stringify(await picker.snapshot(cwd)), /Secret|Private|wa-|first|second|untrusted/);
  const assistant = await resolve("auto");
  assert.equal(assistant.config.provider, "buzz-assistant");
  assert.equal(assistant.config.model, undefined);
  const worker = await resolve(original[1].id);
  assert.equal(worker.config.provider, "first");
  assert.equal(worker.config.model, "buzz");
  assert.equal(worker.initialPrompt, "First message");
  assert.equal(worker.env, undefined);
  assert.equal(worker.config.providerOptions, undefined);
  for (const input of [{ kind: "mcp", provider: "codex" }, { kind: "session", config: { provider: "claude" } }]) {
    assert.equal(await picker.resolve(input), input);
  }
});

test("workspace changes, revoked membership, renamed bindings and failed reloads cannot retarget a draft", async () => {
  const { state, models, resolve } = fixture();
  const choice = (await models())[1].id;
  await assert.rejects(resolve(choice, home), /no longer/);
  await assert.rejects(resolve("first"), /no longer/);
  state.agents.shift();
  await assert.rejects(resolve(choice), /no longer/);
  assert.deepEqual((await models()).map(row => row.label), ["Personal Assistant", "Bo"]);
  const replacement = { ...alpha, agent: "3".repeat(64) };
  state.agents.push({ pubkey: replacement.agent, name: "Ada" });
  state.roster = [replacement, beta];
  assert.equal((await models()).length, 1);
  await assert.rejects(resolve(choice), /verify/);
  state.providers = buzzProviders(state.roster, owner, []);
  await assert.rejects(resolve(choice), /no longer/);
});

test("duplicate identities collapse to the scoped binding and distinct names remain unambiguous", async () => {
  const { state, models, resolve } = fixture([
    alpha, { ...alpha, id: "scoped", channel }, { ...beta, label: "A\u202eda" },
    { id: "other", label: "Personal Assistant", agent: "3".repeat(64) },
    { id: "unrelated", label: "Hidden", agent: "4".repeat(64), channel: "2" + channel.slice(1) },
  ]);
  const original = await models();
  assert.equal(original.length, 4);
  assert.equal(new Set(original.map(row => row.label.toLowerCase())).size, 4);
  assert.doesNotMatch(JSON.stringify(original), /Hidden|\u202e/);
  assert.deepEqual((await Promise.all(original.map(row => resolve(row.id)))).map(r => r.config.provider).sort(),
    ["buzz-assistant", "other", "scoped", "second"]);
  state.roster.reverse();
  assert.deepEqual(await models(), original);
});

test("shared chats intersect posting grants, ownership, active agents and applied bindings again on send", async () => {
  const { state, models, resolve } = fixture();
  state.agents.pop();
  const entries = await models(shared);
  assert.deepEqual(entries.map(row => row.label), ["Personal Assistant", "Ada"]);
  const send = () => resolve(entries[1].id, shared);
  assert.equal((await send()).config.provider, "first");
  state.channel = "2" + channel.slice(1);
  await assert.rejects(send(), /verify/);
  state.channel = channel;
  state.agents = [];
  await assert.rejects(send(), /no longer/);
  state.denied = true;
  await assert.rejects(send(), /verify/);
  await assert.rejects(resolve("auto", shared), /verify/);
  assert.equal((await models(shared)).length, 1);
});

test("a pending launch rejects an ID rebound during verification or client acquisition", async () => {
  const { state, models, resolve } = fixture();
  const choice = (await models())[1].id;
  const pending = resolve(choice);
  state.clients.set("first", {});
  await assert.rejects(pending, /changed during launch/);
  const { verifyRecipient, config } = await resolve(choice);
  assert.equal(Object.hasOwn(config, "verifyRecipient"), false);
  const client = state.clients.get("first");
  verifyRecipient("first", client);
  assert.throws(() => verifyRecipient("second", client), /changed during launch/);
  state.clients.set("first", {});
  assert.throws(() => verifyRecipient("first", state.clients.get("first")), /changed during launch/);
  assert.throws(() => verifyRecipient("first", client), /changed during launch/);
});

test("long duplicate labels start with distinct visible identifiers", async () => {
  const label = "界".repeat(72);
  const { models } = fixture([{ ...alpha, label }, { ...beta, label }]);
  const [, one, two] = await models();
  assert.notEqual(one.label.slice(0, 10), two.label.slice(0, 10));
  for (const row of [one, two]) assert.equal(row.label, "(" + row.id.slice(0, 8) + ") " + label);
});

test("hosted creates require an explicit catalog choice even with raw saved preferences", () => {
  const { picker } = fixture();
  const PICKER = "buzz.chat." + "a".repeat(32);
  for (const provider of ["first", "wa-" + "q".repeat(26), "claude", "buzz-assistant"]) {
    assert.throws(() => picker.requireChoice({ provider, model: "auto" }), /Choose Personal Assistant/);
  }
  assert.throws(() => picker.requireChoice({ provider: PICKER }), /Choose Personal Assistant/);
  picker.requireChoice({ provider: PICKER, model: "auto" });
});

test("a changed catalog refuses stale preferences even if the form substituted auto", async () => {
  const { state, models, resolve } = fixture();
  const old = await models();
  state.agents.shift();
  await assert.rejects(resolve("auto"), /no longer/);
  const current = await models();
  assert.notEqual(old[0].provider, current[0].provider);
  assert.equal((await resolve("auto")).config.provider, "buzz-assistant");
});
