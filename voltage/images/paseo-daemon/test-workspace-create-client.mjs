// The hosted New workspace → Ghost Kitchen workspace form with the channel-create
// permission: choose agents and teammates, review exactly who joins, create,
// and retry the same request. Needs stock Paseo under PASEO_TEST_PREFIX.
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath } from "node:url";

const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Install the stock Paseo test dependencies under PASEO_TEST_PREFIX");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");

const dir = await mkdtemp(join(tmpdir(), "buzz-workspace-create-"));
after(() => rm(dir, { recursive: true, force: true }));
const output = join(dir, "form.cjs");
const host = {
  "react-native": 'export const View = "View";',
  "@getpaseo/plugin/client": "export const useRpc = (contract) => (input) => globalThis.workspaceRpc(contract.name, contract.input.parse(input));",
  "@getpaseo/plugin/client/ui": `import React from "react";
    export const ${["Action", "SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSelect", "SettingsSwitch"]
      .map((name) => `${name} = "${name}"`).join(", ")};
    export const Modal = Object.assign(({ children, ...props }) => React.createElement("Modal", props, children), { Content: "ModalContent" });`,
};
await build({
  entryPoints: [fileURLToPath(new URL("./channels/client/workspace-request.tsx", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")],
  plugins: [{ name: "paseo-host", setup(builder) {
    builder.onResolve({ filter: /^react(\/jsx-runtime)?$/ }, ({ path }) => ({ path: load.resolve(path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(\/ui)?)$/ }, ({ path }) => ({ path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: host[path] }));
  } }],
});
const { WorkspaceRequestForm } = load(output);
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
after(() => { delete globalThis.IS_REACT_ACT_ENVIRONMENT; });

const hex = (n) => n.toString(16).padStart(64, "0");
const [frigg, tyr, graham, stephen] = [hex(2), hex(3), hex(4), hex(5)];
const agents = [{ pubkey: frigg, name: "Frigg" }, { pubkey: tyr, name: "Tyr" }];
const people = [{ pubkey: graham, name: "Graham" }, { pubkey: stephen, name: "Stephen" }];

/** Render the form; `rpc(method, input)` answers every call except the recorded creates. */
async function mount(t, rpc) {
  const creates = [], adds = [];
  globalThis.workspaceRpc = async (method, input) => {
    if (method === "channels.workspace.create") creates.push(input);
    if (method === "channels.workspace.add-teammates") adds.push(input);
    return rpc(method, input, creates.length);
  };
  let view;
  await act(() => { view = create(React.createElement(WorkspaceRequestForm)); });
  t.after(async () => {
    await act(() => view.unmount());
    delete globalThis.workspaceRpc;
  });
  const all = (type) => view.root.findAllByType(type).map(({ props }) => props);
  const ui = {
    creates,
    adds,
    open: () => act(() => view.root.findByType("Action").props.onPress()),
    close: () => act(() => view.root.findByType("Modal").props.onOpenChange(false)),
    rows: () => all("SettingsRow"),
    row: (label) => all("SettingsRow").find((row) => row.label === label),
    switches: () => all("SettingsSwitch"),
    action: (actionLabel) => all("SettingsAction").find((action) => action.actionLabel === actionLabel),
    press: (actionLabel) => act(() => ui.action(actionLabel).onPress()),
    name: (text) => act(() => view.root.findByType("SettingsInput").props.onChangeText(text)),
    turn: (label, on) => act(() => all("SettingsSwitch").find((entry) => entry.label === label).onValueChange(on)),
    addTeammate: (pubkey) => act(() => view.root.findByType("SettingsSelect").props.onValueChange(pubkey)),
  };
  return ui;
}

const team = (overrides = {}) => ({ agents, agentsError: null, people, peopleError: null, ...overrides });

test("two people: one of two profile agents and one teammate join, exactly as reviewed", async (t) => {
  const ui = await mount(t, (method, input) => {
    if (method === "channels.workspace.access") return { create: true, members: true };
    if (method === "channels.workspace.team") return team();
    return { accepted: true, directory: "launch", joined: input.agents, teammates: input.teammates.map((pubkey) => ({ pubkey, ok: true, message: null })) };
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  // Every eligible agent is loaded for selection; all join by default.
  assert.deepEqual(ui.switches().map(({ label, value }) => [label, value]), [["Frigg", true], ["Tyr", true]]);
  assert.equal(ui.action("Review").disabled, true, "a name comes first");
  await ui.name(" Launch ");
  await ui.turn("Tyr", false);
  await ui.addTeammate(graham);
  assert.deepEqual(ui.switches().map(({ label, value }) => [label, value]), [["Frigg", true], ["Tyr", false], ["Graham", true]]);
  assert.equal(ui.creates.length, 0, "choosing never creates anything");

  await ui.press("Review");
  assert.equal(ui.row("Who joins (4)").hint,
    "You, as the channel owner\nThis hosted daemon, as a member\nFrigg, your agent\nGraham, teammate");
  assert.equal(ui.row("Not joining").hint, "Tyr");
  assert.match(ui.row("What stays off").hint, /not shared, so teammates cannot invoke them.*not published.*grant does not change/);
  assert.match(ui.row("Review Launch").hint, /^Private channel/);
  await ui.press("Create workspace");
  assert.deepEqual(ui.creates.map(({ name, agents, teammates }) => ({ name, agents, teammates })),
    [{ name: "Launch", agents: [frigg], teammates: [graham] }]);
  assert.ok(ui.row("Workspace created."));
  assert.equal(ui.row("Joined (4)").hint, "You, as the channel owner\nThis hosted daemon, as a member\nFrigg, your agent\nGraham, teammate");
  assert.equal(ui.action("Retry"), undefined);

  // After success, a new form starts empty with a new request.
  await ui.close();
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  assert.deepEqual(ui.switches().map(({ value }) => value), [true, true]);
});

test("solo: without Manage channel members, no teammate is offered and the owner step is named", async (t) => {
  const ui = await mount(t, (method) => {
    if (method === "channels.workspace.access") return { create: true, members: false };
    if (method === "channels.workspace.team") return team({ people: null });
    return { accepted: true, directory: "solo", joined: [], teammates: [] };
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  assert.match(ui.row("Teammates").hint, /does not include Manage channel members.*People in channels/);
  assert.equal(ui.switches().length, 2, "only agents; nobody to add");
  await ui.name("Solo");
  await ui.press("Exclude all");
  await ui.press("Review");
  assert.equal(ui.row("Who joins (2)").hint, "You, as the channel owner\nThis hosted daemon, as a member");
  assert.equal(ui.row("Not joining").hint, "Frigg, Tyr");
  await ui.press("Create workspace");
  assert.deepEqual(ui.creates[0].agents, []);
  assert.deepEqual(ui.creates[0].teammates, []);
  assert.equal(ui.row("Joined (2)").hint, "You, as the channel owner\nThis hosted daemon, as a member");
});

test("retries resend the same request and choices, even after closing, and surface partial failures", async (t) => {
  const ui = await mount(t, (method, input, count) => {
    if (method === "channels.workspace.access") return { create: true, members: true };
    if (method === "channels.workspace.team") return team();
    if (count === 1) throw new Error("Ghost Kitchen could not confirm the workspace. Retry: a retry returns the same workspace if it was created.");
    if (method === "channels.workspace.add-teammates") return { teammates: [{ pubkey: graham, ok: true, message: null }] };
    return { accepted: true, directory: "launch", joined: [], teammates: [
      { pubkey: graham, ok: false, message: "Their own channel-add setting refuses additions by other people. Ask them to change it, then retry." },
    ] };
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  await ui.name("Launch");
  await ui.turn("Frigg", false);
  await ui.addTeammate(graham);
  await ui.press("Review");
  await ui.press("Create workspace");
  assert.ok(ui.row("Workspace not confirmed"));
  assert.equal(ui.action("Back"), undefined, "a sent create's choices cannot change");

  // Closing keeps the unconfirmed create; reopening offers only its retry.
  await ui.close();
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  assert.ok(ui.row("Who joins (4)"));
  assert.match(ui.action("Retry").label, /same request/);
  await ui.press("Retry");
  assert.ok(ui.row("Workspace created; some steps need attention."));
  assert.match(ui.row("Tyr did not join").error, /archived or deactivated.*Agents in channels/);
  assert.match(ui.row("Graham was not added").error, /channel-add setting/);
  await ui.press("Retry");
  assert.ok(!ui.rows().some(({ label }) => label === "Graham was not added"));
  assert.equal(ui.row("Joined (3)").hint, "You, as the channel owner\nThis hosted daemon, as a member\nGraham, teammate");

  // The result screen's Retry adds only the missing teammate; it never resends the create.
  assert.equal(ui.creates.length, 2);
  assert.equal(ui.adds.length, 1);
  assert.deepEqual(ui.adds[0], { channel: ui.creates[0].request, teammates: [graham] });
  for (const call of ui.creates) {
    assert.deepEqual({ ...call }, { ...ui.creates[0] }, "one request ID, signing time and selection");
  }
  assert.deepEqual(ui.creates[0].agents, [tyr]);
  assert.match(ui.creates[0].request, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
});

test("a definite refusal unlocks the choices; nothing was created", async (t) => {
  const ui = await mount(t, (method, input, count) => {
    if (method === "channels.workspace.access") return { create: true, members: false };
    if (method === "channels.workspace.team") return team({ people: null });
    if (count === 1) return { accepted: false, refused: "One of the chosen agents is no longer one of your agents. Close the form, open it again to reload your agents, and choose again." };
    return { accepted: true, directory: "launch", joined: input.agents, teammates: [] };
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  await ui.name("Launch");
  await ui.turn("Tyr", false);
  await ui.press("Review");
  await ui.press("Create workspace");
  assert.match(ui.row("Nothing was created").error, /no longer one of your agents/);
  assert.equal(ui.switches().find(({ label }) => label === "Frigg").disabled, false, "the choices can change");
  await ui.turn("Frigg", false);
  await ui.turn("Tyr", true);
  await ui.press("Review");
  await ui.press("Create workspace");
  assert.deepEqual(ui.creates[1].agents, [tyr]);
  assert.notEqual(ui.creates[1].request, ui.creates[0].request, "a refused request is never reused");
  assert.ok(ui.row("Workspace created."));
});

test("a refusal after an unconfirmed send keeps the request: the workspace may exist", async (t) => {
  const ui = await mount(t, (method, input, count) => {
    if (method === "channels.workspace.access") return { create: true, members: false };
    if (method === "channels.workspace.team") return team({ people: null });
    if (count === 1) throw new Error("Ghost Kitchen could not confirm the workspace. Retry: a retry returns the same workspace if it was created.");
    return { accepted: false, refused: "Your owner's grant to this daemon is not active. Run setup on your personal host to renew it." };
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  await ui.name("Launch");
  await ui.press("Review");
  await ui.press("Create workspace");
  await ui.press("Retry");
  assert.match(ui.row("Workspace not confirmed").error, /not active.*may already exist/);
  assert.ok(!ui.rows().some(({ label }) => label === "Nothing was created"));
  assert.equal(ui.action("Back"), undefined, "the choices stay locked");
  assert.ok(ui.action("Retry"));
});

test("an unreadable roster is unknown, and a failed agent read is an error", async (t) => {
  const ui = await mount(t, (method) => {
    if (method === "channels.workspace.access") return { create: true, members: false };
    if (method === "channels.workspace.team") return team({ people: null });
    return { accepted: true, directory: "x", joined: null, teammates: [] };
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  await ui.name("Unknown");
  await ui.turn("Tyr", false);
  await ui.press("Review");
  await ui.press("Create workspace");
  assert.match(ui.row("Agents not confirmed").error, /not known whether Frigg joined/);
  assert.equal(ui.row("Joined (2)").hint, "You, as the channel owner\nThis hosted daemon, as a member", "never claimed as joined");
  assert.ok(ui.action("Retry"));

  const failed = await mount(t, (method) => {
    if (method === "channels.workspace.access") return { create: true, members: false };
    return team({ agents: [], agentsError: "Your agents could not be loaded. Close the form and open it again to retry.", people: null });
  });
  await failed.open();
  assert.match(failed.row("Agents not loaded").error, /could not be loaded/);
  assert.ok(!failed.rows().some(({ label }) => label === "You have no agents to add."));
});

test("without channel-create, the request carries the chosen agents and confirms only after sending", async (t) => {
  let resolve;
  const sent = [];
  const ui = await mount(t, (method, input) => {
    if (method === "channels.workspace.access") return { create: false, members: false };
    if (method === "channels.workspace.team") return team({ people: null });
    if (method === "channels.workspace.request") {
      sent.push(input);
      if (sent.length === 1) throw new Error("Check the connection and retry.");
      return new Promise((finish) => { resolve = finish; });
    }
    throw new Error(`unexpected ${method}`);
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  // The same picker: every agent loaded, all chosen.
  assert.deepEqual(ui.switches().map(({ label, value }) => [label, value]), [["Frigg", true], ["Tyr", true]]);
  assert.match(ui.row("Teammate").hint, /owner chooses a teammate when approving/);
  assert.equal(ui.action("Request approval"), undefined, "nothing is sent before Review");
  await ui.name(" Launch ");
  await ui.turn("Tyr", false);
  await ui.press("Review");
  assert.equal(ui.row("Who joins after approval (3)").hint,
    "You, as the channel owner\nThis hosted daemon, as a member\nFrigg, your agent\nA teammate, if your owner chooses one");
  assert.equal(ui.row("Not joining").hint, "Tyr");
  assert.match(ui.row("Review Launch").hint, /can turn off any of these agents but cannot add others/);
  assert.deepEqual(sent, [], "reviewing never sends");

  await ui.press("Request approval");
  assert.equal(ui.row("Request not confirmed").error, "Check the connection and retry.");
  assert.ok(!ui.rows().some(({ label }) => label === "Request sent."));
  // The send stays pending: start it without waiting for its reply.
  await act(() => { ui.action("Retry").onPress(); });
  assert.ok(ui.action("Sending…"));
  assert.deepEqual(sent, [{ name: "Launch", agents: [frigg] }, { name: "Launch", agents: [frigg] }]);
  await act(() => resolve({ accepted: true }));
  assert.match(ui.row("Request sent.").hint, /review Launch, then choose Approve workspace\. Only the agents you chose and approve join/);
  assert.ok(ui.row("Missing Workspace requests?"));
  assert.ok(ui.row("Create workspaces from here?"));
});

test("a solo request sends an explicit empty agent list", async (t) => {
  const sent = [];
  const ui = await mount(t, (method, input) => {
    if (method === "channels.workspace.access") return { create: false, members: false };
    if (method === "channels.workspace.team") return team({ people: null });
    sent.push(input);
    return { accepted: true };
  });
  await ui.open();
  if (ui.action("Advanced")) await ui.press("Advanced");
  await ui.name("Solo");
  await ui.press("Exclude all");
  await ui.press("Review");
  assert.equal(ui.row("Who joins after approval (2)").hint.split("\n").length, 3, "you, the daemon, and an optional teammate");
  await ui.press("Request approval");
  assert.deepEqual(sent, [{ name: "Solo", agents: [] }]);
  assert.ok(ui.row("Request sent."));
});

test("a failed grant read requires a successful retry before requesting approval", async (t) => {
  const sent = [];
  const ui = await mount(t, (method, input) => {
    if (method === "channels.workspace.access") {
      if (!available) throw new Error("relay unavailable");
      return { create: false, members: false };
    }
    if (method === "channels.workspace.team") return team({ people: null });
    sent.push(input);
    return { accepted: true };
  });
  let available = false;
  await ui.open();
  assert.equal(ui.action("Review"), undefined);
  available = true;
  await ui.press("Retry");
  await ui.press("Advanced");
  assert.deepEqual(ui.switches().map(({ label }) => label), ["Frigg", "Tyr"]);
  await ui.name("Fallback");
  await ui.turn("Frigg", false);
  await ui.press("Review");
  await ui.press("Request approval");
  assert.deepEqual(sent, [{ name: "Fallback", agents: [tyr] }]);
});

for (const count of [0, 3, 65]) test("default private team of " + count + " with one invite", async t => {
  const roster = Array.from({ length: count }, (_, i) => ({ pubkey: hex(100 + i), name: "Agent " + i }));
  const ui = await mount(t, (method, input) => {
    if (method === "channels.workspace.access") return { create: true, members: true };
    if (method === "channels.workspace.team") return team({ agents: roster });
    return { accepted: true, directory: "studio", joined: input.agents, teammates: [{ pubkey: graham, ok: true, message: null }] };
  });
  await ui.open();
  await ui.name("Studio");
  await ui.addTeammate(graham);
  assert.equal(ui.action("Advanced").label, "Agents joining (" + count + ")");
  if (count > 64) {
    assert.equal(ui.action("Review").disabled, true);
    await ui.press("Advanced");
    await ui.turn("Agent 64", false);
  }
  assert.equal(ui.action("Review").disabled, false);
  await ui.press("Review");
  await ui.press("Create workspace");
  assert.deepEqual(ui.creates[0].agents, roster.slice(0, 64).map(agent => agent.pubkey));
  assert.deepEqual(ui.creates[0].teammates, [graham]);
});
