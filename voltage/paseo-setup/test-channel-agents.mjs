import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { cp, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";
import { after, test } from "node:test";
import { waitForDaemon } from "./test-daemon-helper.mjs";

// Install Paseo and the matching @getpaseo/client under PASEO_TEST_PREFIX.
// The section is bundled with its real React, Zod and plugin SDK; Paseo's
// host UI components are named placeholders, so the hook-free view returns
// an element tree this test inspects and presses.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");

const hostComponents = ["SettingsAction", "SettingsCard", "SettingsRow", "SettingsSection", "SettingsSelect"];
const stubs = {
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};
const root = await mkdtemp(join(tmpdir(), "buzz-channel-agents-test-"));
after(() => rm(root, { recursive: true, force: true }));
const bundle = async (entry, name, plugins = []) => {
  const outfile = join(root, name);
  await build({
    entryPoints: [fileURLToPath(new URL(entry, import.meta.url))],
    outfile, bundle: true, platform: "node", format: "esm", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error", plugins,
  });
  return import(pathToFileURL(outfile).href);
};
const view = await bundle("./client/channel-agents.tsx", "client.mjs", [{ name: "host-ui", setup(builder) {
  builder.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, ({ path }) => ({ path, namespace: "host" }));
  builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
} }]);
const contract = await bundle("./shared/channel-agents.ts", "shared.mjs");

const OWNER = "f".repeat(64);
const ADA = "a".repeat(64);
const BEA = "b".repeat(64);
const CY = "c".repeat(64);
const DUP = "d".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";
const OPS = "22222222-2222-4222-8222-222222222222";
const snapshot = (pairs = [], patch = {}) => ({
  owner: OWNER,
  channels: [
    { channel_id: OPS, name: "ops", type: "forum", private: false },
    { channel_id: TEAM, name: "team", type: "stream", private: true },
  ],
  agents: [
    { pubkey: ADA, name: "Ada", channels: 2 },
    { pubkey: BEA, name: "Bea", channels: 1 },
    { pubkey: CY, name: "Cy", channels: 0 },
  ],
  pairs, warnings: [], excluded_agents: [], archived_channels: [], ...patch,
});
const pair = (channel, agent, state, patch = {}) => ({
  channel_id: channel, agent, state,
  member: state === "absent" ? false : true, listed: state !== "absent", shared: state === "shared", ...patch,
});
const flush = () => new Promise((resolve) => setImmediate(resolve));

function harness(props = {}) {
  const calls = [];
  const call = (method) => (input) => {
    let resolve, reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    calls.push({ method, input, resolve, reject });
    return promise;
  };
  const current = { targetRevision: "target-1", blocked: false, job: null, ...props };
  const controller = view.startChannelAgents({ read: call("read"), apply: call("apply"), people: call("people") }, current);
  const configure = (patch = {}) => { Object.assign(current, patch); controller.configure({ ...current }); };
  const last = (method) => calls.findLast((entry) => entry.method === method);
  const count = (method) => calls.filter((entry) => entry.method === method).length;
  const answer = async (method, value) => { last(method).resolve(value); await flush(); };
  const fail = async (method) => { last(method).reject(new Error("refused")); await flush(); };
  const state = () => controller.getSnapshot();
  return { controller, calls, configure, last, count, answer, fail, state };
}

// Expand hook-free function components and fragments into plain nodes.
function render(h) {
  const expand = (node) => {
    if (Array.isArray(node)) return node.flatMap(expand);
    if (node == null || typeof node === "boolean") return [];
    if (typeof node !== "object") return [String(node)];
    if (typeof node.type === "function") return expand(node.type(node.props));
    if (node.type === Symbol.for("react.fragment")) return expand(node.props.children);
    return [{ type: node.type, key: node.key, props: node.props, children: expand(node.props.children) }];
  };
  const nodes = [];
  const walk = (list) => list.forEach((node) => { if (typeof node === "object") { nodes.push(node); walk(node.children); } });
  walk(expand(view.ChannelAgentsView({ snapshot: h.state(), controller: h.controller })));
  return {
    nodes,
    text: nodes.map(({ props }) => [props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => nodes.find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    select: (label) => nodes.find(({ type, props }) => type === "SettingsSelect" && props.label === label),
    row: (label) => nodes.find(({ type, props }) => type === "SettingsRow" && props.label === label),
  };
}

test("pair views keep unknown apart from absent and count stale grants as changes", () => {
  const data = snapshot([pair(TEAM, ADA, "shared"), pair(TEAM, BEA, null, { member: null, listed: null, shared: null }), pair(OPS, ADA, "absent", { shared: true })]);
  assert.deepEqual(contract.pairView(data, TEAM, ADA), { state: "shared", listed: true, shared: true });
  assert.deepEqual(contract.pairView(data, TEAM, CY), { state: "absent", listed: false, shared: false });
  assert.deepEqual(contract.pairView(data, TEAM, BEA), { state: null, listed: null, shared: null });
  // A pair outside the snapshot's lists is unknown, never absent.
  assert.deepEqual(contract.pairView(data, TEAM, DUP), { state: null, listed: null, shared: null });
  const table = [
    [{ state: "absent", listed: false, shared: false }, "absent", false],
    [{ state: "absent", listed: false, shared: true }, "absent", true],
    [{ state: "absent", listed: true, shared: false }, "absent", true],
    [{ state: "absent", listed: false, shared: false }, "private", true],
    [{ state: "private", listed: true, shared: false }, "private", false],
    [{ state: "private", listed: true, shared: false }, "shared", true],
    [{ state: "shared", listed: true, shared: true }, "shared", false],
    [{ state: null, listed: null, shared: null }, "absent", false],
  ];
  for (const [pairState, desired, expected] of table)
    assert.equal(contract.pairNeedsChange(pairState, desired), expected, JSON.stringify([pairState, desired]));
  assert.equal(contract.channelAgentsSnapshot.safeParse({ ...data, pairs: [{ ...data.pairs[0], state: "hidden" }] }).success, false);
});

test("a failed read shows unknown, and reads wait for blocking jobs", async () => {
  const h = harness({ blocked: true });
  assert.equal(h.count("read"), 0, "a running job defers the first read");
  h.configure({ blocked: false });
  assert.equal(h.count("read"), 1);
  await h.fail("read");
  const shown = render(h);
  assert.equal(h.state().data, null);
  assert.match(shown.text, /Membership and sharing: unknown/);
  assert.doesNotMatch(shown.text, /Not in channel|None of your agents/);
  assert.equal(shown.select("Channel"), undefined);
  shown.action("Refresh").props.onPress();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "shared")]), results: null });
  assert.equal(h.state().failed, false);
  assert.equal(render(h).select("Channel").props.value, OPS, "the first channel is selected");
});

test("the channel view lists members, keeps unknown pairs read-only, and adds agents as shared", async () => {
  const h = harness();
  const data = snapshot([
    pair(TEAM, ADA, "shared"),
    pair(TEAM, BEA, null, { member: null, listed: null, shared: null }),
    pair(OPS, ADA, "absent", { listed: true, member: false }),
  ]);
  await h.answer("read", { snapshot: data, results: null });
  h.controller.selectChannel(TEAM);
  let shown = render(h);
  assert.equal(shown.select("Ada").props.value, "shared");
  assert.equal(shown.select("Ada").props.hint, "Now: Shared with channel.");
  assert.equal(shown.select("Bea"), undefined, "an unknown pair has no editable control");
  assert.match(shown.row("Bea").props.hint, /Now: unknown/);
  const add = shown.select("Add an agent to #team");
  assert.deepEqual(add.props.options.map(({ value }) => value), ["", CY]);
  assert.equal(add.props.options[1].label, "Cy · in 0 channels");
  h.controller.choose(TEAM, BEA, "absent");
  assert.deepEqual(h.state().desired, {}, "an unknown pair cannot be edited");
  add.props.onValueChange(CY);
  shown = render(h);
  assert.equal(shown.select("Cy").props.value, "shared");
  assert.equal(shown.select("Cy").props.hint, "Now: Not in channel. Pending: Shared with channel.");
  assert.match(shown.text, /Review 1 pending change\. These are your choices, not the relay's state/);
  assert.equal(shown.row("Cy in #team").props.hint, "Not in channel → Shared with channel");
  // Choosing the confirmed state again drops the pending change.
  shown.select("Cy").props.onValueChange("absent");
  assert.deepEqual(h.state().desired, {});
  // A guest entry reads as absent but is still listed; removing it is a change.
  h.controller.selectChannel(OPS);
  shown = render(h);
  assert.equal(shown.select("Ada").props.hint, "Now: listed without posting access.");
});

test("removal is confirmed by agent and channel before anything is applied", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "shared"), pair(TEAM, BEA, "private"), pair(OPS, CY, "private")]), results: null });
  h.controller.selectChannel(TEAM);
  render(h).select("Ada").props.onValueChange("absent");
  render(h).select("Bea").props.onValueChange("shared");
  h.controller.choose(OPS, CY, "absent");
  render(h).action("Apply changes").props.onPress();
  assert.equal(h.count("apply"), 0);
  let shown = render(h);
  assert.equal(shown.row("Remove Ada from #team?").props.hint, "Ada stops replying in #team, including in threads that are open now. Its sharing there is turned off too.");
  // A private agent has no sharing to turn off.
  assert.equal(shown.row("Remove Cy from #ops?").props.hint, "Cy stops replying in #ops, including in threads that are open now.");
  assert.equal(shown.action("Apply changes"), undefined);
  assert.equal(shown.select("Bea").props.disabled, true, "choices are frozen while confirming");
  shown.action("Keep editing").props.onPress();
  assert.equal(h.state().confirming, false);
  render(h).action("Apply changes").props.onPress();
  render(h).action("Remove and apply").props.onPress();
  assert.deepEqual(h.last("apply").input, {
    targetRevision: "target-1",
    changes: [
      { channel_id: OPS, agent: CY, state: "absent" },
      { channel_id: TEAM, agent: ADA, state: "absent" },
      { channel_id: TEAM, agent: BEA, state: "shared" },
    ],
  });
});

test("a stale enabled grant is disabled without a removal confirmation", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, CY, "absent", { shared: true })]), results: null });
  h.controller.selectChannel(TEAM);
  const row = render(h).select("Cy");
  assert.match(row.props.hint, /sharing grant is still enabled/);
  h.controller.choose(TEAM, CY, "absent");
  render(h).action("Apply changes").props.onPress();
  assert.equal(h.state().confirming, false);
  assert.deepEqual(h.last("apply").input.changes, [{ channel_id: TEAM, agent: CY, state: "absent" }]);
});

test("an accepted apply waits for the job, then shows the re-read state and coded failures", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "shared")]), results: null });
  h.controller.choose(TEAM, ADA, "absent");
  h.controller.apply();
  h.controller.confirm();
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  assert.deepEqual(h.state().desired, {}, "intent is never kept as if confirmed");
  h.configure({ blocked: true, job: { phase: "running", message: "Applying 1 channel change…", serial: 1 } });
  assert.equal(h.count("read"), 1);
  h.configure({ blocked: false, job: { phase: "error", message: "1 of 1 channel change did not complete.", serial: 2 } });
  assert.equal(h.count("read"), 2);
  await h.answer("read", {
    snapshot: snapshot([pair(TEAM, ADA, "private")]),
    results: [{ channel_id: TEAM, agent: ADA, requested: "absent", confirmed: "private", ok: false, reason: "not_channel_admin" }],
  });
  h.controller.selectChannel(TEAM);
  const shown = render(h);
  assert.equal(shown.select("Ada").props.value, "private", "the control shows what the relay confirmed");
  const failure = shown.row("Ada in #team");
  assert.equal(failure.props.hint, "Requested: Not in channel. Confirmed after the apply: In channel, private.");
  assert.match(failure.props.error, /has not linked Ada to you yet, which it does when the agent first connects, so only an owner or admin of #team can remove it\. Ask a channel admin/);
});

test("refresh recovers an apply whose job end was never seen", async () => {
  const h = harness({ job: { phase: "done", message: "Applied 1 channel change.", serial: 1 } });
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "private")]), results: null });
  h.controller.choose(TEAM, ADA, "shared");
  h.controller.apply();
  await h.answer("apply", { accepted: true });
  // Status keeps reporting the job state from before the apply.
  h.configure({ job: { phase: "done", message: "Applied 1 channel change.", serial: 1 } });
  assert.equal(h.state().awaitingJob, true);
  assert.equal(render(h).action("Apply changes"), undefined);
  const refresh = render(h).action("Refresh");
  assert.equal(refresh.props.disabled, false);
  refresh.props.onPress();
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("any finished setup job re-reads, since Prepare workspace can add members", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "private")]), results: null });
  h.controller.choose(TEAM, BEA, "private");
  h.configure({ blocked: true, job: { phase: "running", message: "Preparing the workspace…", serial: 1 } });
  assert.equal(h.count("read"), 1);
  h.configure({ blocked: false, job: { phase: "done", message: "Workspace backend is ready.", serial: 2 } });
  assert.equal(h.count("read"), 2);
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "private"), pair(TEAM, BEA, "private")]), results: null });
  assert.deepEqual(h.state().desired, {}, "a choice the job already satisfied is dropped");
  h.controller.selectChannel(TEAM);
  assert.equal(render(h).select("Bea").props.hint, "Now: In channel, private.");
});

test("an apply's job that ends with the same words as the last ends the wait at its new serial", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 channel change.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "private")]), results: null });
  h.controller.choose(TEAM, ADA, "shared");
  h.controller.apply();
  await h.answer("apply", { accepted: true });
  h.configure({ job: done(1) });
  assert.equal(h.state().awaitingJob, true, "the same job state is not the apply's end");
  // The job ran and ended between two polls with the same words.
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("an apply whose job end is seen before its accepted reply still ends the wait", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 channel change.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "private")]), results: null });
  h.controller.choose(TEAM, ADA, "shared");
  h.controller.apply();
  // Status reports the job's end before the reply that accepts the apply.
  h.configure({ job: done(3) });
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("another section's job that ends with the same words as the last still re-reads", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 member change.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "private")]), results: null });
  h.configure({ job: done(1) });
  assert.equal(h.count("read"), 1, "the same job state is not a new end");
  h.configure({ job: done(3) });
  assert.equal(h.count("read"), 2, "a job that ran unseen between two polls still ends");
});

test("a target change drops choices and fences late results", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "shared")]), results: null });
  h.controller.choose(TEAM, ADA, "private");
  h.controller.refresh();
  const stale = h.last("read");
  h.configure({ targetRevision: "target-2" });
  assert.deepEqual(h.state().desired, {});
  assert.equal(h.state().data, null);
  stale.resolve({ snapshot: snapshot([pair(TEAM, ADA, "shared")]), results: null });
  await flush();
  assert.equal(h.state().data, null, "a read for the old target is dropped");
  assert.equal(h.last("read").input.targetRevision, "target-2");
});

test("an unacknowledged apply keeps the choices and asks for a refresh", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "private")]), results: null });
  h.controller.choose(TEAM, ADA, "shared");
  h.controller.apply();
  await h.fail("apply");
  assert.equal(h.state().awaitingJob, false);
  assert.match(render(h).text, /not acknowledged/);
  assert.equal(h.count("read"), 2, "the state is re-read");
});

test("registered agents come first, unregistered ones are offered apart, and archived ones are named", async () => {
  const h = harness();
  // Ada is registered, Bea's registration is unknown, Cy and Dup have none.
  const data = snapshot([pair(TEAM, CY, "private"), pair(TEAM, ADA, "shared")], {
    agents: [
      { pubkey: ADA, name: "Ada", channels: 2, registered: true },
      { pubkey: BEA, name: "Bea", channels: 1, registered: null },
      { pubkey: CY, name: "Cy", channels: 3, registered: false },
      { pubkey: DUP, name: "Ada", channels: 0, registered: false },
    ],
    excluded_agents: [
      { pubkey: "e".repeat(64), reason: "archived", name: "Old Ada", channels: 2 },
      { pubkey: "9".repeat(64), reason: "archived", name: "Older", channels: 0 },
      { pubkey: "8".repeat(64), reason: "not_attested" },
    ],
    archived_channels: [{ channel_id: "33333333-3333-4333-8333-333333333333", name: "old-team" }],
  });
  await h.answer("read", { snapshot: data, results: null });
  h.controller.selectChannel(TEAM);
  let shown = render(h);
  assert.match(shown.text, /Archived channels are not listed here: #old-team\./);
  assert.match(shown.text, /their replies are refused and no mention there starts a session/);
  const rows = shown.nodes.filter(({ type, props }) => type === "SettingsSelect" && !props.label.startsWith("Add") && props.label !== "Channel");
  assert.deepEqual(rows.map(({ props }) => props.label), ["Ada (aaaaaaaa)", "Cy"], "registered first, then the rest");
  assert.match(shown.select("Cy").props.hint, /Not registered with your Sandbox manager\.$/);
  assert.doesNotMatch(shown.select("Ada (aaaaaaaa)").props.hint, /Not registered/);
  // An unknown registration stays with the registered agents; nothing is
  // called unregistered without the manager saying so.
  assert.deepEqual(shown.select("Add an agent to #team").props.options.map(({ value }) => value), ["", BEA]);
  const elsewhere = shown.select("Add an unregistered agent to #team");
  assert.deepEqual(elsewhere.props.options.map(({ value }) => value), ["", DUP]);
  assert.equal(elsewhere.props.options[1].label, "Ada (dddddddd) · in 0 channels", "same names show their keys");
  assert.match(elsewhere.props.hint, /no registration for these agents: older identities, or agents that run somewhere else/);
  elsewhere.props.onValueChange(DUP);
  assert.equal(h.state().desired[`${TEAM}:${DUP}`], "shared", "an unregistered agent can still be added");
  const archived = shown.row("Archived agents hidden: 2.");
  assert.ok(archived, shown.text);
  assert.equal(archived.props.hint, "Archived agents still run and keep their channels. To change an archived agent's channels here, unarchive it first in Your agents above.");
  assert.doesNotMatch(shown.text, /88888888/, "other exclusions are not listed as archived");

  // Without registration data every agent is offered in one list.
  const plain = harness();
  await plain.answer("read", { snapshot: snapshot([]), results: null });
  plain.controller.selectChannel(TEAM);
  shown = render(plain);
  assert.deepEqual(shown.select("Add an agent to #team").props.options.map(({ value }) => value), ["", ADA, BEA, CY]);
  assert.equal(shown.select("Add an unregistered agent to #team"), undefined);
  assert.doesNotMatch(shown.text, /Archived agents/);

  // The contract fills both fields for an older CLI and rejects bad ones.
  const parsed = contract.channelAgentsSnapshot.parse({ ...snapshot([]), excluded_agents: undefined });
  assert.deepEqual(parsed.agents.map(({ registered }) => registered), [null, null, null]);
  assert.deepEqual(parsed.excluded_agents, []);
  assert.equal(contract.channelAgentsSnapshot.safeParse({ ...snapshot([]), agents: [{ pubkey: ADA, name: "Ada", channels: 0, registered: "yes" }] }).success, false);
  assert.deepEqual(contract.agentGroups(data).unregistered.map(({ pubkey }) => pubkey), [CY, DUP]);
});

test("an agent that is a channel's only owner gets its own message", () => {
  const message = contract.channelAgentReasonMessage("last_owner", "Ada", "#team");
  assert.equal(message, "Ada is the only owner of #team, so the relay keeps it there and nothing was removed. Make another member an owner of #team, then apply again.");
  for (const reason of contract.channelAgentReasons) assert.ok(contract.channelAgentReasonMessage(reason, "Ada", "#team"), reason);
});

test("every action has one visible label, and duplicate names stay distinct", async () => {
  const h = harness();
  const data = snapshot([pair(TEAM, ADA, "shared"), pair(TEAM, DUP, "private")], {
    agents: [...snapshot().agents, { pubkey: DUP, name: "Ada", channels: 1 }],
  });
  await h.answer("read", { snapshot: data, results: null });
  h.controller.selectChannel(TEAM);
  h.controller.choose(TEAM, ADA, "absent");
  h.controller.apply();
  const shown = render(h);
  const labels = shown.nodes.filter(({ type }) => type === "SettingsAction" || type === "SettingsSelect").map(({ props }) => props.label);
  assert.equal(new Set(labels).size, labels.length, labels.join(" | "));
  for (const node of shown.nodes.filter(({ type }) => type === "SettingsAction")) assert.ok(node.props.actionLabel);
  assert.ok(shown.select("Ada (aaaaaaaa)") && shown.select("Ada (dddddddd)"));
});

async function until(read, ready, context) {
  const deadline = performance.now() + 20_000;
  while (performance.now() < deadline) {
    const value = await read();
    if (ready(value)) return value;
    await delay(50);
  }
  assert.fail(`Timed out waiting for ${context}`);
}

// The bundled `bin/buzz`: a fixture that records each call and answers from a JSON state file.
function fixture() {
  const assert = require("node:assert/strict");
  const fs = require("node:fs");
  const [format, json, command, action, ...rest] = process.argv.slice(2);
  assert.deepEqual([format, json], ["--format", "json"]);
  assert.match(process.env.BUZZ_PRIVATE_KEY, /^[a-f0-9]{64}$/);
  const path = process.env.FIXTURE;
  const state = JSON.parse(fs.readFileSync(path));
  const input = fs.readFileSync(0, "utf8");
  const print = (value) => console.log(JSON.stringify(value));
  const save = () => fs.writeFileSync(path, JSON.stringify(state));
  // Keep a request running, so the next one arrives while setup is busy.
  const hold = (ms) => { if (ms) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };
  // The CLI derives the owner public key locally (`buzz paseo identity`).
  if (command === "paseo" && action === "identity") { const ecdh = require("node:crypto").createECDH("secp256k1"); ecdh.setPrivateKey(process.env.BUZZ_PRIVATE_KEY, "hex"); print({ pubkey: ecdh.getPublicKey("hex", "compressed").slice(2) }); process.exit(0); }
  if (command === "paseo" && action === "onboarding") print({ channels: [], agents: [], gateway_admitted: false });
  else if (action === "profile") print({ stored: false, github_login: null, git_name: null, git_email: null, github_token: null, git_signing_key: null, via_profile: null, op_token: null, codex_login: null, models: null });
  else if (action === "workspace") print([]);
  else if (action === "registered-settings" && rest[0] === "list") { hold(state.holdList); print({ agents: [], truncated: false }); }
  else if (action === "channel-agents" && rest[0] === "show") {
    state.shows = (state.shows ?? 0) + 1; save();
    if (state.failShow) { console.error("SECRET_RELAY_TEXT relay error 500"); process.exit(2); }
    hold(state.holdShow);
    print(state.snapshot);
  } else if (action === "channel-agents" && rest[0] === "people") {
    state.people = [...(state.people ?? []), JSON.parse(input)];
    save();
    print(state.peopleReport);
    if (!state.peopleReport.ok) { console.error("SECRET_RELAY_TEXT"); process.exit(4); }
  } else if (action === "channel-agents" && rest[0] === "set") {
    const { changes } = JSON.parse(input);
    hold(state.holdSet);
    state.sets = [...(state.sets ?? []), changes];
    const results = changes.map((change) => {
      const refused = change.state === "absent" && state.refuseRemoval;
      const pair = state.snapshot.pairs.find((entry) => entry.channel_id === change.channel_id && entry.agent === change.agent);
      if (!refused) {
        state.snapshot.pairs = state.snapshot.pairs.filter((entry) => entry !== pair);
        if (change.state !== "absent") state.snapshot.pairs.push({ channel_id: change.channel_id, agent: change.agent, member: true, listed: true, shared: change.state === "shared", state: change.state });
      }
      return { channel_id: change.channel_id, agent: change.agent, requested: change.state, steps: [], completed: [], confirmed: refused ? pair.state : change.state, ok: !refused, reason: refused ? "not_channel_admin" : null, detail: refused ? "relay rejected event: invalid: SECRET_RELAY_TEXT" : null };
    });
    save();
    print({ results, snapshot: state.snapshot, warnings: [] });
    if (results.some(({ ok }) => !ok)) { console.error("SECRET_RELAY_TEXT"); process.exit(4); }
  } else assert.fail("Unexpected Ghost Kitchen command " + [command, action, ...rest].join(" "));
}

test("installed plugin reads and applies through the owner CLI without leaking relay text", { timeout: 120_000 }, async (t) => {
  const { createHostClient } = await import(load.resolve("@getpaseo/client/node"));
  const paseocli = join(prefix, "node_modules", ".bin", "paseo");
  const exec = promisify(execFile);
  const home = await mkdtemp(join(tmpdir(), "buzz-channel-agents-"));
  const statePath = join(home, "fixture.json");
  const state = () => readFile(statePath, "utf8").then(JSON.parse);
  const update = (value) => writeFile(statePath, JSON.stringify(value));
  await update({ snapshot: snapshot([pair(TEAM, ADA, "shared"), pair(TEAM, BEA, "private")]) });
  const pluginDir = join(home, "bundle");
  await cp(fileURLToPath(new URL(".", import.meta.url)), pluginDir, { recursive: true });
  await mkdir(join(pluginDir, "bin"));
  const helper = `#!${process.execPath}\n(${fixture})();\n`;
  await writeFile(join(pluginDir, "bin/buzz"), helper, { mode: 0o700 });
  await writeFile(join(pluginDir, "shared/release.json"), JSON.stringify({
    sourceRevision: "a".repeat(40), binarySha256: createHash("sha256").update(helper).digest("hex"),
    platform: process.platform, arch: process.arch,
  }));
  const listener = createServer().listen(0, "127.0.0.1");
  await once(listener, "listening");
  const host = "127.0.0.1:" + listener.address().port;
  listener.close();
  const pathOnlyNode = join(home, "path-only-node");
  await mkdir(pathOnlyNode);
  await symlink(process.execPath, join(pathOnlyNode, "node"));
  const env = { HOME: home, PATH: pathOnlyNode, FIXTURE: statePath, PASEO_LISTEN: host, PASEO_RELAY_ENABLED: "false", PASEO_DICTATION_ENABLED: "false" };
  const options = { env, timeout: 20_000 };
  const client = createHostClient(host, { clientId: "buzz-channel-agents-test", clientType: "cli" });
  const daemon = spawn(paseocli, ["daemon", "run"], { env, stdio: "ignore" });
  const closed = once(daemon, "close");
  t.after(async () => {
    await client.close();
    daemon.kill("SIGTERM");
    await closed;
    await rm(home, { recursive: true, force: true });
  });
  await waitForDaemon(daemon, exec, paseocli, options);
  await exec(paseocli, ["daemon", "config", "set", "pluginsEnabled", "true"], options);
  await exec(paseocli, ["daemon", "reload"], options);
  await exec(paseocli, ["plugin", "install", pluginDir], options);
  await client.connect();
  await until(async () => {
    const items = await client.listPlugins();
    const failed = items.find(({ id, status }) => id === "buzz-setup" && status === "failed");
    assert.ok(!failed, failed?.error);
    return items;
  }, (items) => items.some(({ id, status }) => id === "buzz-setup" && status === "running"), "Ghost Kitchen Setup to start");
  const { clientBundle } = (await client.getPluginCatalog()).find(({ id }) => id === "buzz-setup");
  assert.ok(clientBundle.includes("Agents in channels"));
  const rpc = (method, input = {}) => client.invokePluginRpc("buzz-setup", "setup." + method, input);
  const revision = async () => (await rpc("status")).targetRevision;
  const hostConfig = await client.invokePluginRpc("buzz-setup", "settings.buzz-host.read", {});
  await client.invokePluginRpc("buzz-setup", "settings.buzz-host.write", {
    revision: hostConfig.revision,
    values: { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: pluginDir },
  });
  await rpc("identity");
  await assert.rejects(rpc("channel-agents.read", { targetRevision: await revision() }), /Check your owner identity and Ghost Kitchen access/);
  assert.equal((await rpc("access")).admission, "admitted");
  await assert.rejects(rpc("channel-agents.read", { targetRevision: "stale" }), /Ghost Kitchen connection changed/);

  const read = await rpc("channel-agents.read", { targetRevision: await revision() });
  assert.deepEqual(read.results, null);
  assert.deepEqual(read.snapshot.pairs.map(({ agent, state }) => [agent, state]), [[ADA, "shared"], [BEA, "private"]]);

  // Sections read when they open. A read that arrives during another short
  // request waits for it, in either order, instead of failing.
  const target = await revision();
  await update({ ...(await state()), holdList: 1500 });
  const listing = rpc("registered-settings.list", { targetRevision: target });
  await delay(300);
  assert.equal((await rpc("channel-agents.read", { targetRevision: target })).snapshot.pairs.length, 2);
  assert.deepEqual(await listing, { agents: [], truncated: false });
  await update({ ...(await state()), holdList: 0, holdShow: 1500 });
  const showing = rpc("channel-agents.read", { targetRevision: target });
  await delay(300);
  assert.deepEqual(await rpc("registered-settings.list", { targetRevision: target }), { agents: [], truncated: false });
  assert.equal((await showing).snapshot.pairs.length, 2);
  await update({ ...(await state()), holdShow: 0 });

  await update({ ...(await state()), refuseRemoval: true, holdSet: 1500 });
  const changes = [
    { channel_id: TEAM, agent: ADA, state: "absent" },
    { channel_id: TEAM, agent: CY, state: "shared" },
  ];
  await rpc("channel-agents.apply", { targetRevision: await revision(), changes });
  // A running job refuses a read at once; reads wait only for short requests.
  const refusedAt = Date.now();
  await assert.rejects(rpc("channel-agents.read", { targetRevision: await revision() }), /already running/);
  assert.ok(Date.now() - refusedAt < 1000, "a read does not wait for a running job");
  const finished = await until(() => rpc("status"), ({ job }) => job?.phase !== "running", "the apply job");
  assert.equal(finished.job.phase, "error");
  assert.match(finished.job.message, /1 of 2 channel changes did not complete/);
  assert.deepEqual((await state()).sets, [changes]);
  const after = await rpc("channel-agents.read", { targetRevision: await revision() });
  assert.deepEqual(after.results.map(({ agent, ok, reason }) => [agent, ok, reason]), [[ADA, false, "not_channel_admin"], [CY, true, null]]);
  assert.ok(!JSON.stringify(after).includes("SECRET_RELAY_TEXT"), "relay text never reaches the client");
  assert.ok(!finished.job.message.includes("SECRET_RELAY_TEXT"));
  await assert.rejects(
    rpc("channel-agents.apply", { targetRevision: await revision(), changes: [changes[0], changes[0]] }),
    /./,
    "duplicate pairs are refused at the contract",
  );
  // The same apply again ends with the same words. Status was not read while
  // it ran, yet it reports a new job state, so sections see this end too.
  await rpc("channel-agents.apply", { targetRevision: await revision(), changes });
  await until(() => rpc("channel-agents.read", { targetRevision: target }).catch(() => null), Boolean, "the repeated apply job");
  const repeated = await rpc("status");
  assert.deepEqual([repeated.job.phase, repeated.job.message], [finished.job.phase, finished.job.message]);
  assert.ok(repeated.job.serial > finished.job.serial, "a job end with the same words has a new serial");
  assert.equal((await rpc("status")).job.serial, repeated.job.serial, "an unchanged job keeps its serial");

  // Allowlist edits go through the owner CLI; a refusal keeps its fixed reason
  // and never carries relay text.
  const edit = { targetRevision: await revision(), channel_id: TEAM, agent: ADA, action: "set", people: [BEA] };
  await update({ ...(await state()), peopleReport: { ok: true, reason: null, people: [BEA] } });
  assert.deepEqual(await rpc("channel-agents.people", edit), { ok: true, reason: null, people: [BEA] });
  assert.deepEqual((await state()).people, [{ channel_id: TEAM, agent: ADA, action: "set", people: [BEA] }]);
  await update({ ...(await state()), peopleReport: { ok: false, reason: "feature_unavailable", people: null } });
  const refused = await rpc("channel-agents.people", { ...edit, targetRevision: await revision() });
  assert.deepEqual(refused, { ok: false, reason: "feature_unavailable", people: null });
  assert.ok(!JSON.stringify(refused).includes("SECRET_RELAY_TEXT"));
  await assert.rejects(rpc("channel-agents.people", { ...edit, targetRevision: await revision(), action: "wipe" }), /./, "unknown actions are refused at the contract");
  await assert.rejects(rpc("channel-agents.people", { ...edit, targetRevision: "stale" }), /Ghost Kitchen connection changed/);

  await update({ ...(await state()), failShow: true });
  await assert.rejects(rpc("channel-agents.read", { targetRevision: await revision() }), (error) => {
    assert.match(error.message, /Their state is unknown/);
    assert.doesNotMatch(error.message, /SECRET_RELAY_TEXT/);
    return true;
  });
});

test("a solo channel with private agents offers one action that queues sharing them all for review", async () => {
  const soloChannels = (solo) => [
    { channel_id: OPS, name: "ops", type: "forum", private: false, solo: false },
    { channel_id: TEAM, name: "team", type: "stream", private: true, solo },
  ];
  const pairs = [pair(TEAM, ADA, "private"), pair(TEAM, BEA, "shared"), pair(TEAM, CY, "private"), pair(OPS, ADA, "private")];
  assert.deepEqual(contract.privateAgentsForShareAll(snapshot(pairs, { channels: soloChannels(true) })), []);
  // A team channel offers sharing when the owner selects it.
  for (const solo of [false, null]) {
    const h = harness();
    await h.answer("read", { snapshot: snapshot(pairs, { channels: soloChannels(solo) }), results: null });
    assert.equal(render(h).action("Share all in #team"), undefined, String(solo));
    h.controller.selectChannel(TEAM);
    assert.match(render(h).action("Share all in #team").props.hint, /members can invoke it and its configured tools/);
  }
  const h = harness();
  await h.answer("read", { snapshot: snapshot(pairs, { channels: soloChannels(true) }), results: null });
  assert.equal(h.state().channel, OPS);
  assert.equal(render(h).action("Share all in #team"), undefined);
  h.controller.shareAll(TEAM);
  assert.deepEqual(h.state().desired, {});
  h.controller.selectChannel(TEAM);
  let shown = render(h);
  const notice = shown.action("Share all in #team");
  assert.equal(notice.props.label, "Private in #team: Ada, Cy. Your private agents here can hand off your work without sharing.");
  assert.match(notice.props.hint, /choose Apply changes/);
  notice.props.onPress();
  assert.equal(h.count("apply"), 0, "Share all only queues changes");
  assert.equal(h.state().channel, TEAM);
  shown = render(h);
  assert.match(shown.text, /Review 2 pending changes/);
  assert.equal(shown.row("Ada in #team").props.hint, "In channel, private → Shared with channel");
  assert.equal(shown.row("Cy in #team").props.hint, "In channel, private → Shared with channel");
  assert.equal(shown.action("Share all in #team").props.disabled, true, "already queued");
  // You can still keep one private before applying.
  shown.select("Cy").props.onValueChange("private");
  render(h).action("Apply changes").props.onPress();
  assert.deepEqual(h.last("apply").input.changes, [{ channel_id: TEAM, agent: ADA, state: "shared" }]);
});

test("adding an agent queues it shared in both private and open channels", async () => {
  const channels = [
    { channel_id: OPS, name: "ops", type: "forum", private: false, solo: false },
    { channel_id: TEAM, name: "team", type: "stream", private: true, solo: true },
  ];
  const h = harness();
  await h.answer("read", { snapshot: snapshot([], { channels }), results: null });
  h.controller.selectChannel(TEAM);
  let shown = render(h);
  const add = shown.select("Add an agent to #team");
  assert.match(add.props.hint, /members can invoke it and its configured tools/);
  add.props.onValueChange(ADA);
  assert.equal(render(h).row("Ada in #team").props.hint, "Not in channel → Shared with channel");
  h.controller.selectChannel(OPS);
  shown = render(h);
  assert.match(shown.select("Add an agent to #ops").props.hint, /members can invoke it and its configured tools/);
  shown.select("Add an agent to #ops").props.onValueChange(BEA);
  assert.equal(render(h).row("Bea in #ops").props.hint, "Not in channel → Shared with channel");
  render(h).select("Bea").props.onValueChange("private");
  assert.equal(render(h).row("Bea in #ops").props.hint, "Not in channel → In channel, private");
});

const withFeatures = (grant_v2, pairs, extra = {}) =>
  snapshot(pairs, { features: { grant_v2, grant_create_only: false, sharing_choice: false }, ...extra });

test("without grant-v2 the allowlist controls are absent and nothing is sent", async () => {
  // A snapshot from an older CLI has no features at all; the contract turns every one off.
  assert.deepEqual(contract.channelAgentsSnapshot.parse(snapshot([])).features, { grant_v2: false, grant_create_only: false, sharing_choice: false });
  for (const data of [snapshot([pair(TEAM, ADA, "shared")]), withFeatures(false, [pair(TEAM, ADA, "shared")])]) {
    const h = harness();
    await h.answer("read", { snapshot: data, results: null });
    h.controller.selectChannel(TEAM);
    const shown = render(h);
    assert.equal(shown.action("Restrict"), undefined);
    assert.equal(shown.row("Ada: access"), undefined);
    assert.match(shown.row("Who can invoke shared agents").props.hint, /need relay support \(grant-v2\)/);
    await h.controller.editPeople(TEAM, ADA, "set", []);
    await h.controller.editPeople(TEAM, ADA, "clear");
    assert.equal(h.count("people"), 0, "no request is made without grant-v2");
  }
});

test("owners edit a shared agent's allowlist and the relay's re-read decides what shows", async () => {
  const h = harness();
  const restricted = (people) => withFeatures(true, [pair(TEAM, ADA, "shared", { people }), pair(TEAM, BEA, "private")]);
  await h.answer("read", { snapshot: restricted(null), results: null });
  h.controller.selectChannel(TEAM);
  let shown = render(h);
  assert.equal(shown.row("Ada: access").props.hint, "Who can invoke it: every channel member who can post.");
  assert.equal(shown.row("Bea: access"), undefined, "a private agent has no allowlist");
  assert.doesNotMatch(shown.text, /need relay support/);
  const reads = h.count("read");
  const restrict = shown.nodes.find(({ props }) => props.actionLabel === "Restrict");
  restrict.props.onPress();
  assert.deepEqual(h.last("people").input, { targetRevision: "target-1", channel_id: TEAM, agent: ADA, action: "set", people: [] });
  assert.equal(h.state().applying, true, "controls lock while the edit runs");
  await h.answer("people", { ok: true, reason: null, people: [] });
  assert.equal(h.count("read"), reads + 1, "the relay is re-read after an edit");
  await h.answer("read", { snapshot: restricted([]), results: null });
  shown = render(h);
  assert.equal(shown.row("Ada: access").props.hint, "Who can invoke it: only you.");
  // A restricted agent lists its people; each can be removed, and the restriction lifted.
  await h.controller.refresh();
  await h.answer("read", { snapshot: restricted([CY]), results: null });
  shown = render(h);
  assert.equal(shown.row("Ada: access").props.hint, "Who can invoke it: you and Person cccccccc.");
  shown.nodes.find(({ props }) => props.actionLabel === "Remove").props.onPress();
  assert.deepEqual(h.last("people").input.people, [CY]);
  assert.equal(h.last("people").input.action, "remove");
  await h.answer("people", { ok: false, reason: "invalid_people", people: [CY] });
  assert.match(render(h).text, /allowlist in #team was not valid/);
  await h.answer("read", { snapshot: restricted([CY]), results: null });
  render(h).nodes.find(({ props }) => props.actionLabel === "Lift restriction").props.onPress();
  assert.equal(h.last("people").input.action, "clear");
});

test("allowlist edits do nothing for unshared, unknown or blocked pairs", async () => {
  const h = harness();
  await h.answer("read", {
    snapshot: withFeatures(true, [pair(TEAM, ADA, "private"), pair(TEAM, BEA, null, { member: null, listed: null, shared: null })]),
    results: null,
  });
  await h.controller.editPeople(TEAM, ADA, "set", []);
  await h.controller.editPeople(TEAM, BEA, "set", []);
  assert.equal(h.count("people"), 0);
  const blocked = harness({ blocked: true });
  await blocked.controller.editPeople(TEAM, ADA, "set", []);
  assert.equal(blocked.count("people"), 0);
});

test("the contract carries allowlists, bounded and read-only on the members panel", () => {
  const parsed = contract.channelAgentsSnapshot.parse(withFeatures(true, [pair(TEAM, ADA, "shared", { people: [BEA] })]));
  assert.deepEqual(contract.pairPeople(parsed, TEAM, ADA), [BEA]);
  assert.equal(contract.pairPeople(parsed, TEAM, BEA), null);
  assert.equal(contract.channelAgentsSnapshot.safeParse(withFeatures(true, [pair(TEAM, ADA, "shared", { people: Array(65).fill(BEA) })])).success, false);
  assert.equal(contract.allowlistSummary(null, String), "Who can invoke it: every channel member who can post.");
  for (const reason of ["feature_unavailable", "not_shared", "invalid_people"])
    assert.ok(contract.channelAgentReasonMessage(reason, "Ada", "#team").length > 20, reason);
});

test("invited owner reviews only missing private additions, with exclusions", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot([pair(TEAM, ADA, "shared")]), results: null });
  h.controller.selectChannel(TEAM);
  assert.equal(render(h).action("Review team").props.label, "Agents joining (2)");
  render(h).action("Review team").props.onPress();
  assert.equal(h.count("apply"), 0);
  render(h).select("Cy").props.onValueChange("absent");
  assert.deepEqual(view.pendingChanges(h.state()).map(({ channel_id, agent, state }) => [channel_id, agent, state]), [[TEAM, BEA, "private"]]);
  h.controller.joinTeam("missing");
  assert.equal(h.count("apply"), 0);
});

// The single-agent path in the onboarding guide: one agent, one channel, nothing else pending.
const DEE = "e".repeat(64);
const crowded = () => snapshot([
  pair(TEAM, ADA, "shared"), pair(TEAM, BEA, "private"), pair(TEAM, CY, "absent"), pair(TEAM, DEE, "absent"),
  pair(OPS, ADA, "absent"), pair(OPS, BEA, "absent"), pair(OPS, CY, "absent"), pair(OPS, DEE, "absent"),
], { agents: [
  { pubkey: ADA, name: "Ada", channels: 1 }, { pubkey: BEA, name: "Bea", channels: 1 },
  { pubkey: CY, name: "Cy", channels: 0 }, { pubkey: DEE, name: "Dee", channels: 0 },
] });
const changes = (h) => view.pendingChanges(h.state()).map(({ channel_id, agent, state, from }) => [channel_id, agent, from, state]);

test("one agent in one channel: Agents joining counts candidates, only the picked agent is staged, and the diff is exactly that pair", async () => {
  const h = harness();
  await h.answer("read", { snapshot: crowded(), results: null });
  h.controller.selectChannel(TEAM);
  let shown = render(h);
  // No unrelated pending edits to start with.
  assert.deepEqual(changes(h), []);
  assert.doesNotMatch(shown.text, /Review \d+ pending changes?\./);
  // Candidates, not pending joins: nothing is staged yet and two agents are eligible.
  assert.equal(shown.action("Review team").props.label, "Agents joining (2)");
  assert.deepEqual(shown.select("Add an agent to #team").props.options.map(({ value }) => value), ["", CY, DEE]);
  // Pick one agent from the add list. It stages Shared with channel, truthfully.
  shown.select("Add an agent to #team").props.onValueChange(CY);
  shown = render(h);
  assert.deepEqual(changes(h), [[TEAM, CY, "absent", "shared"]], "exactly one pending change: that agent in that channel");
  assert.equal(shown.action("Review team"), undefined, "Review team disappears once anything is pending");
  assert.match(shown.text, /Review 1 pending change\./);
  assert.equal(shown.row("Cy in #team").props.hint, "Not in channel → Shared with channel");
  assert.equal(shown.action("Apply changes").props.disabled, false);
  assert.doesNotMatch(shown.text, /includes the other channels/);
  // The other candidate and the existing members are untouched.
  assert.equal(shown.select("Dee"), undefined, "an absent agent is not a row until it is picked");
  assert.deepEqual(shown.select("Add an agent to #team").props.options.map(({ value }) => value), ["", DEE]);
  assert.equal(shown.select("Ada").props.value, "shared");
  assert.equal(shown.select("Ada").props.hint, "Now: Shared with channel.");
  assert.equal(shown.select("Bea").props.value, "private");
  assert.equal(shown.select("Bea").props.hint, "Now: In channel, private.");
  // Present but not shared: the owner changes the same row before applying.
  shown.select("Cy").props.onValueChange("private");
  assert.deepEqual(changes(h), [[TEAM, CY, "absent", "private"]]);
  assert.equal(render(h).row("Cy in #team").props.hint, "Not in channel → In channel, private");
  // Apply sends exactly that diff and nothing about Ada, Bea, Dee or #ops.
  render(h).action("Apply changes").props.onPress();
  assert.equal(h.state().confirming, false, "adding is not a removal, so there is no confirmation");
  assert.deepEqual(h.last("apply").input, { targetRevision: "target-1", changes: [{ channel_id: TEAM, agent: CY, state: "private" }] });
  // The relay's re-read confirms it; the other rows are as they were.
  await h.answer("apply", { accepted: true });
  await h.answer("read", {
    snapshot: snapshot([
      pair(TEAM, ADA, "shared"), pair(TEAM, BEA, "private"), pair(TEAM, CY, "private"), pair(TEAM, DEE, "absent"),
      pair(OPS, ADA, "absent"), pair(OPS, BEA, "absent"), pair(OPS, CY, "absent"), pair(OPS, DEE, "absent"),
    ], { agents: crowded().agents }),
    results: null,
  });
});

test("one agent in one channel: another pending edit is visible in the list and says Apply changes includes it", async () => {
  const h = harness();
  await h.answer("read", { snapshot: crowded(), results: null });
  h.controller.choose(OPS, DEE, "shared");
  h.controller.selectChannel(TEAM);
  let shown = render(h);
  assert.equal(shown.action("Review team"), undefined, "an existing pending edit also hides Review team");
  shown.select("Add an agent to #team").props.onValueChange(CY);
  shown = render(h);
  assert.deepEqual(changes(h), [[OPS, DEE, "absent", "shared"], [TEAM, CY, "absent", "shared"]]);
  assert.ok(shown.row("Apply changes includes the other channels listed here too."), "the list warns that other channels are included");
  assert.ok(shown.row("Dee in #ops"), "the unrelated edit is listed by name");
});

test("Review team contrast: it stages every eligible absent agent, which a single-agent add does not", async () => {
  const h = harness();
  await h.answer("read", { snapshot: crowded(), results: null });
  h.controller.selectChannel(TEAM);
  render(h).action("Review team").props.onPress();
  assert.deepEqual(changes(h), [[TEAM, CY, "absent", "private"], [TEAM, DEE, "absent", "private"]]);
  assert.equal(render(h).action("Review team"), undefined);
  assert.equal(render(h).select("Ada").props.hint, "Now: Shared with channel.", "existing members are left alone");
});
