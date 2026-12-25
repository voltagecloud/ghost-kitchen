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
// The card is bundled with its real React, Zod and plugin SDK; Paseo's host
// UI components are named placeholders, so the hook-free view returns an
// element tree this test inspects and presses.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");

const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect"];
const stubs = {
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};
const root = await mkdtemp(join(tmpdir(), "buzz-channel-settings-test-"));
after(() => rm(root, { recursive: true, force: true }));
const hostUi = { name: "host-ui", setup(builder) {
  builder.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, ({ path }) => ({ path, namespace: "host" }));
  builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
} };
const bundle = async (entry, name, plugins = []) => {
  const outfile = join(root, name);
  await build({
    entryPoints: [fileURLToPath(new URL(entry, import.meta.url))],
    outfile, bundle: true, platform: "node", format: "esm", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error", plugins,
  });
  return import(pathToFileURL(outfile).href);
};
const view = await bundle("./client/channel-settings.tsx", "client.mjs", [hostUi]);
const members = await bundle("./client/channel-members.tsx", "members.mjs", [hostUi]);
const contract = await bundle("./shared/channel-settings.ts", "shared.mjs");

const OWNER = "f".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";
const OPS = "22222222-2222-4222-8222-222222222222";

const settings = (patch = {}) => ({
  channel_id: TEAM, name: "team", description: "Team work", type: "stream", visibility: "open",
  listed: true, archived: false, role: "owner", can_edit: true, ...patch,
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
  const current = { targetRevision: "target-1", channel: TEAM, blocked: false, job: null, ...props };
  const controller = view.startChannelSettings({ read: call("read"), check: call("check"), apply: call("apply") }, current);
  const configure = (patch = {}) => { Object.assign(current, patch); controller.configure({ ...current }); };
  const last = (method) => calls.findLast((entry) => entry.method === method);
  const count = (method) => calls.filter((entry) => entry.method === method).length;
  const answer = async (method, value) => { last(method).resolve(value); await flush(); };
  const fail = async (method, message = "refused") => { last(method).reject(new Error(message)); await flush(); };
  const state = () => controller.getSnapshot();
  return { controller, calls, configure, last, count, answer, fail, state };
}

async function opened(data = settings()) {
  const h = harness();
  await h.answer("read", { settings: data, result: null });
  return h;
}

// Expand hook-free function components and fragments into plain nodes.
function expandTree(element) {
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
  walk(expand(element));
  return {
    nodes,
    text: nodes.map(({ props }) => [props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => nodes.find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    select: (label) => nodes.find(({ type, props }) => type === "SettingsSelect" && props.label === label),
    input: (label) => nodes.find(({ type, props }) => type === "SettingsInput" && props.label === label),
  };
}
const render = (h, workspaces = []) =>
  expandTree(view.ChannelSettingsView({ snapshot: h.state(), controller: h.controller, fallbackName: "#team", workspaces }));

test("relay and CLI failures map to fixed reasons, and relay text never appears", () => {
  for (const [stderr, reason] of [
    ['{"error":"conflict","message":"conflict: channel_name_taken: an open channel named \\"x\\" already exists SECRET_RELAY_TEXT"}', "name_taken"],
    ['{"error":"auth","message":"channel_not_allowed: the relay refused: SECRET_RELAY_TEXT"}', "not_allowed"],
    ['{"error":"conflict","message":"conflict: channel_archived: the channel is archived"}', "archived"],
    ['{"error":"conflict","message":"conflict: channel_changed: SECRET_RELAY_TEXT"}', "changed"],
    ['{"error":"other","message":"channel_not_found: no channel"}', "not_found"],
    ['{"error":"usage","message":"invalid_channel_settings: channel name is required"}', "invalid"],
    ['{"error":"other","message":"channel_update_refused: the relay refused the change: SECRET_RELAY_TEXT"}', "refused"],
    ['{"error":"other","message":"channel_update_unconfirmed: re-read"}', "unconfirmed"],
    ['{"error":"auth","message":"channel settings require the owner\'s direct signing key"}', "delegated"],
    ["error: unrecognized subcommand 'show'", "bundle"],
    ['{"error":"relay_membership_required"}', "admission"],
    ["SECRET_RELAY_TEXT relay error 500", "unavailable"],
  ]) {
    assert.equal(contract.channelSettingsReason(stderr), reason, stderr);
    assert.doesNotMatch(contract.channelSettingsMessage(reason, "#team"), /SECRET_RELAY_TEXT/);
  }
  assert.match(contract.channelSettingsMessage("not_allowed", "#team"), /Only an owner or admin of #team/);
});

test("edits become a request of only what differs, and the CLI's rules refuse bad input first", async () => {
  const data = settings();
  assert.deepEqual(view.requestOf({ data, name: "team", description: "Team work", archive: "keep" }), {});
  assert.deepEqual(view.requestOf({ data, name: "  #payments ", description: "Team work", archive: "archive" }), { name: "  #payments ", archived: true });
  assert.deepEqual(view.requestOf({ data, name: "team", description: "", archive: "keep" }), { description: "" });
  assert.match(view.editRefusal({ data, name: "  # ", description: "", archive: "keep" }), /Enter a channel name/);
  assert.match(view.editRefusal({ data, name: "team", description: "x".repeat(1001), archive: "keep" }), /at most 1000 characters/);
  // An archived channel is renamed only with its unarchive in the same change.
  const archived = settings({ archived: true });
  assert.match(view.editRefusal({ data: archived, name: "other", description: "Team work", archive: "keep" }), /Choose Unarchive/);
  assert.equal(view.editRefusal({ data: archived, name: "other", description: "Team work", archive: "unarchive" }), null);
  assert.deepEqual(contract.channelSettingsChangesOf(data, { name: "#team " }), { name: null, description: null, archived: null });
});

test("a rename is checked, reviewed with what it changes, applied, and re-read after the job", async () => {
  const h = await opened();
  let shown = render(h, ["payments-review"]);
  assert.match(shown.text, /#team · open stream · active/);
  assert.match(shown.text, /Deleting a channel is permanent, so it is not offered here/);
  assert.equal(shown.action("Review").props.disabled, true, "nothing to review yet");
  shown.input("Channel name").props.onChangeText("payments");
  shown = render(h, ["payments-review"]);
  shown.action("Review").props.onPress();
  await flush();
  assert.deepEqual(h.last("check").input, { targetRevision: "target-1", channel: TEAM, request: { name: "payments" } });
  assert.equal(h.state().checking, true);
  await h.answer("check", { settings: settings(), changes: { name: "payments", description: null, archived: null }, taken: false });
  shown = render(h, ["payments-review"]);
  assert.match(shown.text, /Rename #team to #payments/);
  assert.match(shown.text, /The Paseo name and directory of payments-review stay as they are/);
  assert.match(shown.text, /#team becomes #payments in Ghost Kitchen channel lists and in these Ghost Kitchen Setup sections/);
  assert.match(shown.text, /Paseo inbox and thread list keep labelling the channel with that workspace name/);
  assert.doesNotMatch(shown.text, /Paseo channel list, inbox and thread list/);
  assert.match(shown.text, /#team becomes free for another channel/);
  assert.equal(shown.input("Channel name").props.disabled, true, "edits are fixed while reviewing");
  shown.action("Apply").props.onPress();
  await flush();
  assert.deepEqual(h.last("apply").input, { targetRevision: "target-1", channel: TEAM, request: { name: "payments" } });
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  assert.match(render(h).text, /Applying the channel settings/);
  h.configure({ job: { phase: "running", message: "Applying channel settings…", serial: 1 }, blocked: true });
  assert.equal(h.count("read"), 1, "no read while the job runs");
  h.configure({ job: { phase: "done", message: "Applied", serial: 2 }, blocked: false });
  assert.equal(h.count("read"), 2, "the finished job re-reads the relay");
  await h.answer("read", { settings: settings({ name: "payments" }), result: { channel_id: TEAM, ok: true, reason: null, changes: { name: "payments", description: null, archived: null } } });
  shown = render(h);
  assert.match(shown.text, /#payments · open stream · active/);
  assert.equal(shown.input("Channel name").props.initialValue, "payments", "the form shows the re-read name");
});

test("a taken open name blocks the apply, and an unknown check says the relay still refuses", async () => {
  const h = await opened();
  render(h).input("Channel name").props.onChangeText("ops");
  render(h).action("Review").props.onPress();
  await flush();
  await h.answer("check", { settings: settings(), changes: { name: "ops", description: null, archived: null }, taken: true });
  let shown = render(h);
  assert.match(shown.text, /#ops is taken/);
  assert.equal(shown.action("Apply").props.disabled, true);
  await h.controller.confirm();
  assert.equal(h.count("apply"), 0);
  shown.action("Keep editing").props.onPress();
  render(h).action("Review").props.onPress();
  await flush();
  await h.answer("check", { settings: settings(), changes: { name: "ops", description: null, archived: null }, taken: null });
  shown = render(h);
  assert.match(shown.text, /The relay still refuses a taken name/);
  assert.equal(shown.action("Apply").props.disabled, false);
});

test("archive names the channel and says what it changes; unarchive and rename go together", async () => {
  const h = await opened();
  render(h).select("Archive state").props.onValueChange("archive");
  render(h).action("Review").props.onPress();
  await flush();
  assert.deepEqual(h.last("check").input.request, { archived: true });
  await h.answer("check", { settings: settings(), changes: { name: null, description: null, archived: true }, taken: false });
  let shown = render(h, ["payments-review"]);
  assert.match(shown.text, /Archive #team\?/);
  for (const fact of [
    /Nobody can post, reply or react in #team/,
    /Members stay members, can still read its history, and can leave/,
    /the relay refuses its replies/,
    /a mention sent before the archive does not start a session/,
    /retires payments-review within about a minute/,
    /The workspace record, its directory and its Paseo project stay/,
    /#team keeps its name reserved/,
    /does not bring back sessions that ended/,
  ])
    assert.match(shown.text, fact);
  assert.ok(shown.action("Archive #team"), "the confirmation names the channel");

  // An archived channel: name and description wait for Unarchive.
  const a = await opened(settings({ archived: true }));
  shown = render(a);
  assert.match(shown.text, /#team is archived/);
  assert.equal(shown.input("Channel name").props.disabled, true);
  shown.select("Archive state").props.onValueChange("unarchive");
  shown = render(a);
  assert.equal(shown.input("Channel name").props.disabled, false);
  shown.input("Channel name").props.onChangeText("team-two");
  render(a).action("Review").props.onPress();
  await flush();
  assert.deepEqual(a.last("check").input.request, { name: "team-two", archived: false });
  await a.answer("check", { settings: settings({ archived: true }), changes: { name: "team-two", description: null, archived: false }, taken: false });
  shown = render(a);
  assert.deepEqual(shown.nodes.filter(({ props }) => /^(Unarchive|Rename) #team/.test(props.label ?? "")).map(({ props }) => props.label), ["Unarchive #team", "Rename #team to #team-two", "Unarchive #team?"]);
  assert.match(shown.text, /memberships never changed/);
  assert.ok(shown.action("Unarchive #team"));
});

test("a member sees the settings read-only, a failed read is unknown, and a moved channel resets the edits", async () => {
  const m = await opened(settings({ role: "member", can_edit: false }));
  let shown = render(m);
  assert.match(shown.text, /Only an owner or admin of #team can rename it/);
  assert.equal(shown.input("Channel name"), undefined);
  assert.equal(shown.action("Review"), undefined);

  const f = harness();
  await f.fail("read", "Could not read the channel. SECRET? no");
  shown = render(f);
  assert.match(shown.text, /Settings of #team: unknown/);
  assert.equal(shown.input("Channel name"), undefined, "no form over unknown settings");
  shown.action("Retry").props.onPress();
  assert.equal(f.count("read"), 2);

  const c = await opened();
  render(c).input("Channel name").props.onChangeText("renamed");
  render(c).action("Review").props.onPress();
  await flush();
  await c.answer("check", { settings: settings({ archived: true }), changes: { name: "renamed", description: null, archived: null }, taken: false });
  shown = render(c);
  assert.match(shown.text, /#team changed since it was read/);
  assert.equal(c.state().review, null);
  assert.equal(c.state().name, "team");
});

test("a channel or target change fences late results, and the last failed apply is shown by reason", async () => {
  const h = harness();
  h.configure({ channel: OPS });
  assert.equal(h.count("read"), 2, "the new channel is read at once");
  h.calls[0].resolve({ settings: settings(), result: null });
  await flush();
  assert.equal(h.state().data, null, "the late read of the old channel is dropped");
  assert.equal(h.last("read").input.channel, OPS);
  await h.answer("read", { settings: settings({ channel_id: OPS, name: "ops" }), result: { channel_id: OPS, ok: false, reason: "name_taken", changes: { name: "team", description: null, archived: null } } });
  const shown = render(h);
  assert.match(shown.text, /#ops · open stream/);
  assert.match(shown.text, /An open channel with this name already exists/);
  // An apply the server refused keeps nothing pending and re-reads.
  const a = await opened();
  render(a).input("Description (optional)").props.onChangeText("");
  render(a).action("Review").props.onPress();
  await flush();
  await a.answer("check", { settings: settings(), changes: { name: null, description: "", archived: null }, taken: false });
  assert.match(render(a).text, /Clear the description of #team/);
  render(a).action("Apply").props.onPress();
  await flush();
  await a.fail("apply", "A Ghost Kitchen request is already running.");
  assert.match(render(a).text, /already running/);
  assert.equal(a.count("read"), 2, "an unacknowledged apply re-reads");
});

test("a fast job whose final words repeat the last job's ends the wait at its new serial", async () => {
  const done = (serial) => ({ phase: "done", message: "Archived #team, confirmed by re-reading the relay.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { settings: settings(), result: null });
  render(h).select("Archive state").props.onValueChange("archive");
  render(h).action("Review").props.onPress();
  await flush();
  await h.answer("check", { settings: settings(), changes: { name: null, description: null, archived: true }, taken: false });
  render(h).action("Archive #team").props.onPress();
  await flush();
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  // A poll in flight before the apply reports the same state.
  h.configure({ job: done(1) });
  assert.equal(h.state().awaitingJob, true, "the same job state is not the apply's end");
  // The job ran and ended between polls with the same words: no running state is seen.
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false, "the new serial ends the wait");
  assert.equal(h.count("read"), 2, "and the settings are re-read");
});

test("an apply whose job end is seen before its accepted reply still ends the wait", async () => {
  const done = (serial) => ({ phase: "done", message: "Archived #team, confirmed by re-reading the relay.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { settings: settings(), result: null });
  render(h).select("Archive state").props.onValueChange("archive");
  render(h).action("Review").props.onPress();
  await flush();
  await h.answer("check", { settings: settings(), changes: { name: null, description: null, archived: true }, taken: false });
  render(h).action("Archive #team").props.onPress();
  await flush();
  // Status reports the job's end before the reply that accepts the apply.
  h.configure({ job: done(3) });
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("another section's job that ends with the same words as the last still re-reads the channel", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 channel change.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { settings: settings(), result: null });
  h.configure({ job: done(1) });
  assert.equal(h.count("read"), 1, "the same job state is not a new end");
  h.configure({ job: done(3) });
  assert.equal(h.count("read"), 2, "a job that ran unseen between two polls still ends");
});

test("People in channels lists an archived channel read-only and hosts Channel settings for the selection", async () => {
  const snapshot = {
    owner: OWNER,
    channels: [
      { channel_id: OPS, name: "ops", type: "forum", private: false, archived: true, role: "owner", members: [{ pubkey: OWNER, role: "owner" }, { pubkey: "a".repeat(64), role: "member" }] },
      { channel_id: TEAM, name: "team", type: "stream", private: true, archived: false, role: "owner", members: [{ pubkey: OWNER, role: "owner" }] },
    ],
    identities: [{ pubkey: OWNER, class: "self", name: "Taylor", community: true }, { pubkey: "a".repeat(64), class: "person", name: "Alice", community: true }],
    community_known: true,
    warnings: [],
  };
  const calls = [];
  const controller = members.startChannelMembers(
    { read: (input) => new Promise((resolve) => calls.push({ input, resolve })), apply: async () => ({ accepted: true }) },
    { targetRevision: "target-1", blocked: false, job: null },
  );
  calls[0].resolve({ snapshot, results: null });
  await flush();
  controller.selectChannel(OPS);
  const hosted = [];
  const shown = expandTree(members.ChannelMembersView({
    snapshot: controller.getSnapshot(), controller,
    settings: (channel, name) => { hosted.push([channel, name]); return null; },
  }));
  assert.deepEqual(hosted, [[OPS, "#ops"]]);
  assert.deepEqual(shown.select("Channel").props.options.map(({ label }) => label), ["#ops · archived · you are an owner", "#team · you are an owner"]);
  assert.match(shown.text, /#ops is archived, so its members are shown but cannot change/);
  assert.match(shown.text, /Alice \(aaaaaaaa\)/, "members stay in view");
  assert.equal(shown.select("Alice (aaaaaaaa)"), undefined, "no role choices in an archived channel");
  assert.doesNotMatch(shown.text, /Add a person to #ops/);
  controller.choose(OPS, "a".repeat(64), "absent");
  assert.deepEqual(controller.getSnapshot().desired, {});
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

test("installed plugin reads, checks and applies channel settings through the owner CLI without leaking relay text", { timeout: 120_000 }, async (t) => {
  const { createHostClient } = await import(load.resolve("@getpaseo/client/node"));
  const paseocli = join(prefix, "node_modules", ".bin", "paseo");
  const exec = promisify(execFile);
  const home = await mkdtemp(join(tmpdir(), "buzz-channel-settings-"));
  const statePath = join(home, "fixture.json");
  const state = () => readFile(statePath, "utf8").then(JSON.parse);
  const update = (value) => writeFile(statePath, JSON.stringify(value));
  await update({ channel: settings() });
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
  const client = createHostClient(host, { clientId: "buzz-channel-settings-test", clientType: "cli" });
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
  assert.ok(clientBundle.includes("Channel settings for"));
  const rpc = (method, input = {}) => client.invokePluginRpc("buzz-setup", "setup." + method, input);
  const revision = async () => (await rpc("status")).targetRevision;
  const hostConfig = await client.invokePluginRpc("buzz-setup", "settings.buzz-host.read", {});
  await client.invokePluginRpc("buzz-setup", "settings.buzz-host.write", {
    revision: hostConfig.revision,
    values: { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: pluginDir },
  });
  await rpc("identity");
  await assert.rejects(rpc("channel-settings.read", { targetRevision: await revision(), channel: TEAM }), /Check your owner identity and Ghost Kitchen access/);
  assert.equal((await rpc("access")).admission, "admitted");
  await assert.rejects(rpc("channel-settings.read", { targetRevision: "stale", channel: TEAM }), /Ghost Kitchen connection changed/);

  const read = await rpc("channel-settings.read", { targetRevision: await revision(), channel: TEAM });
  assert.deepEqual(read, { settings: settings(), result: null });
  await assert.rejects(rpc("channel-settings.check", { targetRevision: await revision(), channel: TEAM, request: { name: " # " } }), /Enter a channel name/);
  await assert.rejects(rpc("channel-settings.check", { targetRevision: await revision(), channel: TEAM, request: { topic: "x" } }), /./, "unknown fields are refused at the contract");

  // The review: a taken name is reported, nothing is written.
  const checked = await rpc("channel-settings.check", { targetRevision: await revision(), channel: TEAM, request: { name: "ops" } });
  assert.deepEqual(checked, { settings: settings(), changes: { name: "ops", description: null, archived: null }, taken: true });
  assert.equal((await state()).writes, undefined);

  // The apply runs as a setup job, then the read shows the relay's state.
  await update({ ...(await state()), holdUpdate: 1000 });
  await rpc("channel-settings.apply", { targetRevision: await revision(), channel: TEAM, request: { name: "payments", archived: true } });
  await assert.rejects(rpc("channel-settings.read", { targetRevision: await revision(), channel: TEAM }), /already running/);
  let finished = await until(() => rpc("status"), ({ job }) => job?.phase !== "running", "the apply job");
  assert.equal(finished.job.phase, "done");
  assert.equal(finished.job.message, "Renamed and archived #payments, confirmed by re-reading the relay.");
  assert.deepEqual((await state()).writes, [{ name: "payments", archived: true }]);
  const after = await rpc("channel-settings.read", { targetRevision: await revision(), channel: TEAM });
  assert.equal(after.settings.name, "payments");
  assert.equal(after.settings.archived, true);
  assert.deepEqual(after.result, { channel_id: TEAM, ok: true, reason: null, changes: { name: "payments", description: null, archived: true } });
  assert.equal((await rpc("channel-settings.read", { targetRevision: await revision(), channel: OPS })).result, null, "a result belongs to its channel");

  // A refusal verified on a real relay maps to a fixed reason.
  await update({ ...(await state()), holdUpdate: 0, refuse: '{"error":"auth","message":"channel_not_allowed: the relay refused: SECRET_RELAY_TEXT"}' });
  await rpc("channel-settings.apply", { targetRevision: await revision(), channel: TEAM, request: { archived: false } });
  finished = await until(() => rpc("status"), ({ job }) => job?.phase !== "running", "the refused job");
  assert.equal(finished.job.phase, "error");
  assert.match(finished.job.message, /^Only an owner or admin of this channel can rename it/);
  const refused = await rpc("channel-settings.read", { targetRevision: await revision(), channel: TEAM });
  assert.deepEqual([refused.result.ok, refused.result.reason], [false, "not_allowed"]);
  assert.equal(refused.settings.archived, true, "nothing changed");
  assert.ok(!JSON.stringify([refused, finished]).includes("SECRET_RELAY_TEXT"), "relay text never reaches the client");

  for (const [stderr, message] of [
    ["SECRET_RELAY_TEXT relay error 500", /could not be completed or confirmed/],
    ["error: unrecognized subcommand 'show'", /does not support channel settings/],
    ['{"error":"other","message":"channel_not_found: no channel SECRET_RELAY_TEXT"}', /no longer exists/],
  ]) {
    await update({ ...(await state()), refuse: undefined, failShow: stderr });
    await assert.rejects(rpc("channel-settings.read", { targetRevision: await revision(), channel: TEAM }), (error) => {
      assert.match(error.message, message);
      assert.doesNotMatch(error.message, /SECRET_RELAY_TEXT/);
      return true;
    });
  }
});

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
  const hold = (ms) => { if (ms) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };
  const id = rest.find((arg) => arg.startsWith("--id="))?.slice(5);
  const channel = () => ({ ...state.channel, channel_id: id, ...(id === state.channel.channel_id ? {} : { name: "ops" }) });
  // The CLI derives the owner public key locally (`buzz paseo identity`).
  if (command === "paseo" && action === "identity") { const ecdh = require("node:crypto").createECDH("secp256k1"); ecdh.setPrivateKey(process.env.BUZZ_PRIVATE_KEY, "hex"); print({ pubkey: ecdh.getPublicKey("hex", "compressed").slice(2) }); process.exit(0); }
  if (command === "paseo" && action === "onboarding") print({ channels: [], agents: [], gateway_admitted: false });
  else if (action === "profile") print({ stored: false, github_login: null, git_name: null, git_email: null, github_token: null, git_signing_key: null, via_profile: null, op_token: null, codex_login: null, models: null });
  else if (action === "workspace") print([]);
  else if (action === "channel" && rest[0] === "show") {
    if (state.failShow) { console.error(state.failShow); process.exit(2); }
    print(channel());
  } else if (action === "channel" && rest[0] === "update") {
    const request = JSON.parse(input);
    const current = channel();
    const changes = {
      name: request.name !== undefined && request.name !== current.name ? request.name : null,
      description: request.description !== undefined && request.description !== (current.description ?? "") ? request.description : null,
      archived: request.archived !== undefined && request.archived !== current.archived ? request.archived : null,
    };
    if (rest.includes("--check")) { print({ channel: current, changes, taken: changes.name === "ops" }); return; }
    hold(state.holdUpdate);
    if (state.refuse) { console.error(state.refuse); process.exit(3); }
    state.writes = [...(state.writes ?? []), request];
    if (changes.name !== null) state.channel.name = changes.name;
    if (changes.description !== null) state.channel.description = changes.description || null;
    if (changes.archived !== null) state.channel.archived = changes.archived;
    save();
    print({ channel: channel(), changed: Object.values(changes).some((value) => value !== null) });
  } else assert.fail("Unexpected Ghost Kitchen command " + [command, action, ...rest].join(" "));
}
