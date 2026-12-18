// The workspace People panel: rendering by role, add, remove and role
// change wiring, and each reason the CLI reports. Needs stock Paseo under
// PASEO_TEST_PREFIX.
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

const dir = await mkdtemp(join(tmpdir(), "buzz-people-client-"));
after(() => rm(dir, { recursive: true, force: true }));
const output = join(dir, "people.cjs");
const host = {
  "react-native": 'export const Pressable = "Pressable", Text = "Text", View = "View";'
    + 'export const StyleSheet = { create: (styles) => styles }; export const Platform = { OS: "web", select: (o) => o.web ?? o.default };',
  "@getpaseo/plugin/client": `export const useRpc = (contract) => (input) => globalThis.peopleRpc(contract.name, contract.input.parse(input));
    export const useAgents = () => [];
    export const useWorkspace = (id, select) => { const w = globalThis.paseoHost.workspaces[id]; return w ? select(w) : null; };
    export const useWorkspaces = () => [];`,
  "@getpaseo/plugin/client/ui": `export const ${["ScrollView", "SettingsAction", "SettingsCard", "SettingsRow", "SettingsSelect", "WorkspaceRowBadge"]
    .map((name) => `${name} = "${name}"`).join(", ")};`,
};
await build({
  entryPoints: [fileURLToPath(new URL("./channels/client/people.tsx", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")],
  plugins: [{ name: "paseo-host", setup(builder) {
    builder.onResolve({ filter: /^react(\/jsx-runtime)?$/ }, ({ path }) => ({ path: load.resolve(path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(\/ui)?)$/ }, ({ path }) => ({ path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: host[path] }));
  } }],
});
const { peoplePanel, contributePeople } = load(output);
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
after(() => { delete globalThis.IS_REACT_ACT_ENVIRONMENT; });

const hex = (n) => n.toString(16).padStart(64, "0");
const [me, ana, bo, cy, gw, ghost] = [hex(1), hex(2), hex(3), hex(4), hex(5), hex(6)];
const channelId = "11111111-1111-4111-8111-000000000001";
const sharedDir = `/home/fixture/workspaces/@${channelId}`;
const snapshotFor = (path) => ({
  status: "live", error: null, refreshedAt: 1,
  channels: [{ channel: channelId, name: "launch", directory: "launch", path, people: [], threads: [] }],
});
const gateway = { pubkey: gw, name: "Ana's gateway", role: "member", live: true, bound: true, flag: null };
const view = (overrides = {}) => ({
  channel: { id: channelId, name: "launch", archived: false, private: true },
  role: "owner", canEdit: true, canGuest: false,
  people: [
    { pubkey: me, name: "Me", role: "owner", self: true, editable: false, gateways: [] },
    { pubkey: ana, name: "Ana", role: "member", self: false, editable: true, gateways: [gateway] },
    { pubkey: bo, name: "Bo", role: "admin", self: false, editable: true, gateways: [] },
  ],
  others: [], strays: [], community: [{ pubkey: cy, name: "Cy" }], warnings: [], ...overrides,
});

/** Mount the panel on a workspace at `path`; `rpc(name, input)` answers; writes are recorded. */
async function mount(t, { path = "/home/fixture/workspaces/launch", rpc }) {
  const writes = [];
  globalThis.paseoHost = { workspaces: { ws1: { id: "ws1", directory: path } } };
  globalThis.peopleRpc = async (name, input) => {
    if (name === "channels.workspace.people.set") writes.push(input);
    return rpc(name, input);
  };
  const Panel = peoplePanel(() => snapshotFor(path), () => null);
  let tree;
  await act(() => { tree = create(React.createElement(Panel, { workspaceId: "ws1", host: { id: "host" } })); });
  t.after(async () => { await act(() => tree.unmount()); delete globalThis.peopleRpc; delete globalThis.paseoHost; });
  const all = (type) => tree.root.findAllByType(type).map(({ props }) => props);
  return {
    writes,
    rows: () => all("SettingsRow"),
    row: (label) => all("SettingsRow").find((row) => row.label === label),
    actions: () => all("SettingsAction"),
    selects: () => all("SettingsSelect"),
    select: (label) => all("SettingsSelect").find((row) => row.label === label),
  };
}

test("an owner edits everyone but themselves and owners, and sees each gateway under its person", async (t) => {
  const ui = await mount(t, { rpc: () => view() });
  assert.deepEqual(ui.selects().map((entry) => entry.label), ["Ana", "Bo", "Add a person"]);
  assert.equal(ui.row("Me").hint, `${me.slice(0, 8)}… · owner · you`);
  assert.equal(ui.row("Gateway Ana's gateway").hint, `${gw.slice(0, 8)}… · member`);
  // A hosted daemon cannot assign guests: the roles omit it and the panel says where.
  assert.deepEqual(ui.select("Ana").options.map((option) => option.value), ["member", "admin", "absent"]);
  assert.equal(ui.row("Guests").hint, "Assign guests from Ghost Kitchen Setup");
});

test("the owner's own key offers the guest role", async (t) => {
  const ui = await mount(t, { rpc: () => view({ canGuest: true }) });
  assert.deepEqual(ui.select("Ana").options.map((option) => option.value), ["member", "admin", "guest", "absent"]);
  assert.equal(ui.row("Guests"), undefined);
});

test("an admin edits too; a member or guest, and an archived channel, read only", async (t) => {
  const admin = await mount(t, { rpc: () => view({ role: "admin" }) });
  assert.ok(admin.select("Ana"));
});

for (const [name, overrides, hint] of [
  ["member", { role: "member", canEdit: false }, /Owners and admins change the list/],
  ["guest", { role: "guest", canEdit: false }, /Owners and admins change the list/],
  ["an archived channel", { canEdit: false, channel: { id: channelId, name: "launch", archived: true, private: true } }, /archived/],
]) {
  test(`${name} reads the list and cannot change it`, async (t) => {
    const ui = await mount(t, { rpc: () => view({ ...overrides, people: view().people.map((p) => ({ ...p, editable: false })) }) });
    assert.deepEqual(ui.selects(), [], "no controls");
    assert.match(ui.row("launch").hint, hint);
    assert.ok(ui.row("Ana"));
    assert.ok(ui.row("Gateway Ana's gateway"));
  });
}

test("a reader the owner key cannot act as still gets the list", async (t) => {
  const ui = await mount(t, { rpc: () => view({ role: null, canEdit: false, people: [{ pubkey: ana, name: "Ana", role: "member", self: false, editable: false, gateways: [] }] }) });
  assert.deepEqual(ui.selects(), []);
  assert.ok(ui.row("Ana"));
});

test("shared and owned workspaces both get the panel for their own channel", async (t) => {
  const reads = [];
  for (const path of [sharedDir, "/home/fixture/workspaces/launch"]) {
    await mount(t, { path, rpc: (name, input) => { reads.push(input.channel); return view(); } });
  }
  assert.deepEqual(reads, [channelId, channelId]);
});

test("add, role change and remove send exactly one change for that person, then re-read", async (t) => {
  let reads = 0;
  const ui = await mount(t, { rpc: (name) => {
    if (name === "channels.workspace.people") { reads += 1; return view(); }
    return { results: [{ ok: true, reason: null, message: null, gateways: [] }] };
  } });
  await act(() => ui.select("Add a person").onValueChange(cy));
  await act(() => ui.select("Ana").onValueChange("admin"));
  await act(() => ui.select("Bo").onValueChange("absent"));
  assert.deepEqual(ui.writes, [
    { channel: channelId, changes: [{ pubkey: cy, role: "member" }] },
    { channel: channelId, changes: [{ pubkey: ana, role: "admin" }] },
    { channel: channelId, changes: [{ pubkey: bo, role: "absent" }] },
  ]);
  assert.equal(reads, 4, "the first read and one after each write");
});

test("each skip or refusal shows its fixed reason, and a gateway that did not follow", async (t) => {
  const ui = await mount(t, { rpc: (name) => name === "channels.workspace.people" ? view() : { results: [{
    pubkey: ana, ok: false, reason: "demote_first", message: "Demote this admin to member first, then remove them.",
    gateways: [{ pubkey: gw, reason: "unconfirmed", message: "Ghost Kitchen could not confirm this change. Retry: what already changed stays changed." }],
  }] } });
  await act(() => ui.select("Ana").onValueChange("absent"));
  assert.equal(ui.row("Not changed").error, "Demote this admin to member first, then remove them.");
  assert.match(ui.row(`Gateway ${gw.slice(0, 8)}…`).error, /could not confirm/);
});

test("a gateway whose person is gone or restricted is flagged", async (t) => {
  const ui = await mount(t, { rpc: () => view({
    people: [{ ...view().people[1], role: "guest", gateways: [{ ...gateway, flag: "person_restricted" }] }],
    strays: [{ ...gateway, pubkey: ghost, name: "Orphan", flag: "person_gone" }],
  }) });
  assert.match(ui.row("Gateway Ana's gateway").error, /guest, but this gateway can still post/);
  assert.match(ui.row("Gateway Orphan").error, /no longer in this channel/);
});

test("a failed load offers a Retry action that reloads the roster", async (t) => {
  let attempts = 0;
  const ui = await mount(t, { rpc: () => {
    attempts += 1;
    if (attempts === 1) throw new Error("offline");
    return view();
  } });
  assert.match(ui.row("People").error, /could not be loaded/);
  const retry = ui.actions().find((entry) => entry.actionLabel === "Retry");
  assert.ok(retry, "failed load shows a Retry button");
  await act(() => retry.onPress());
  assert.equal(attempts, 2);
  assert.ok(ui.row("Me"));
});

test("the panel is contributed only where the host opens workspace panels", () => {
  const panels = [];
  contributePeople({ addWorkspacePanel: (entry) => { panels.push(entry); return () => {}; } }, () => null, () => null);
  assert.deepEqual(panels.map(({ id, title }) => [id, title]), [["buzz-people", "People"]]);
  assert.equal(typeof contributePeople({}, () => null, () => null), "function");
});
