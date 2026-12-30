import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Install the stock Paseo test dependencies under PASEO_TEST_PREFIX");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");

const dir = await mkdtemp(join(tmpdir(), "buzz-channels-client-"));
after(() => rm(dir, { recursive: true, force: true }));
const output = join(dir, "plugin.cjs");
const host = {
  "react-native": 'export const Image = "Image", Pressable = "Pressable", Text = "Text", TextInput = "TextInput", View = "View", ScrollView = "ScrollView";'
    + 'export const StyleSheet = { create: (styles) => styles }, Linking = {};'
    + 'export const Platform = { OS: "web", select: (options) => options.web ?? options.default };',
  "@getpaseo/plugin/client": `export const openExternalUrl = (url) => {
      if (globalThis.onOpenExternalUrl) return globalThis.onOpenExternalUrl(url);
      throw new Error("Unexpected call to openExternalUrl");
    };
    export const useComposer = () => globalThis.draftComposer;
    export const useNewWorkspace = () => globalThis.newWorkspaceSetup;
    export const useComposers = (query) => globalThis.mentionComposers(query);
    export const useAgent = (id, select) => globalThis.taskAgent == null ? null : select ? select(globalThis.taskAgent) : globalThis.taskAgent;
    export const usePaseo = () => globalThis.paseoHost;
    // The host's live sessions and workspaces, as a test sets them in globalThis.paseoHost.
    export const useAgents = (query) => (globalThis.paseoHost?.agents ?? []).filter((agent) => !query.hosts || query.hosts.includes(agent.hostId ?? "host"))
      .filter((agent) => query.where(agent)).reduce((groups, agent) => {
        const key = query.groupBy(agent);
        const group = groups.find((entry) => entry.key === key);
        if (group) group.items.push({ id: agent.id }); else groups.push({ key, items: [{ id: agent.id }] });
        return groups;
      }, []);
    export const useWorkspace = (id, select) => {
      const workspace = globalThis.paseoHost?.workspaces?.[id];
      return workspace ? (select ? select(workspace) : workspace) : null;
    };
    export const useWorkspaces = (query) => Object.values(globalThis.paseoHost?.workspaces ?? {}).filter((workspace) => query.where(workspace))
      .map((workspace) => ({ id: workspace.id, key: workspace.id }));
    export const useRpc = (contract) => (input) => globalThis.workspaceRequestRpc(contract.name, contract.input.parse(input));`,
  "@getpaseo/plugin/client/ui": `import React from "react";
    export const ${["Action", "Combobox", "ComposerPill", "Icon", "Markdown", "ScrollView", "SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSelect", "SettingsSwitch", "SidebarRow", "TextInput", "WorkspaceRowBadge"]
      .map((name) => `${name} = "${name}"`).join(", ")};
    export const Modal = Object.assign(({ children, ...props }) => React.createElement("Modal", props, children), { Content: "ModalContent" });
    export const useToast = () => ({ error() {}, show() {} });
    export function FlatList({ data, renderItem, keyExtractor }) {
      return data.map((item) => React.createElement(React.Fragment, { key: keyExtractor(item) }, renderItem({ item })));
    }`,
};
await build({
  stdin: { contents: 'export {contributeMentions} from "./channels/client/mentions.tsx"; export {default, registerClient, sharedReads} from "./channels/index.client.tsx"; export {IntakeForm, contributeLificIntake} from "./channels/client/lific-intake.tsx";',
    resolveDir: fileURLToPath(new URL(".", import.meta.url)), loader: "tsx" },
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")],
  plugins: [{ name: "paseo-host", setup(builder) {
    builder.onResolve({ filter: /^react(\/jsx-runtime)?$/ }, ({ path }) => ({ path: load.resolve(path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(\/ui)?)$/ }, ({ path }) => ({ path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: host[path] }));
  } }],
});
const contribute = load(output).default;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
after(() => { delete globalThis.IS_REACT_ACT_ENVIRONMENT; });

const theme = { colors: { foreground: "#111", foregroundMuted: "#555" } };
const start = () => () => {};
/**
 * The plugin contributed to a fake client. `opened` records each screen and
 * panel the client opened and each RPC it called; `rpc(name, input)` answers
 * RPCs (by default it rejects).
 */
function fixture({ pills, items = new Map(), rpc = async (name) => { throw new Error(`Unexpected RPC ${name}`); } } = {}) {
  const transformers = new Map();
  const renderers = new Map(), screens = new Map(), sidebar = new Map(), badges = new Map(), views = new Map(), subscriptions = new Map();
  const newWorkspaceItems = new Map(), panels = new Map();
  const opened = [];
  const register = (items) => (entry) => { items.set(entry.id, entry); return () => items.delete(entry.id); };
  const cleanup = contribute({
    addScreen: register(screens),
    addTimelineTransformer: register(transformers),
    addTimelineRenderer(entry) { renderers.set(entry.kind, entry); return () => renderers.delete(entry.kind); },
    addSidebarHeaderItem: register(sidebar),
    addWorkspaceRowBadgeItem: register(badges),
    addSidebarView: register(views),
    addNewWorkspaceItem: register(newWorkspaceItems),
    addWorkspacePanel: register(panels),
    addComposerItem: register(items),
    ...(pills ? { addComposerPillItem: register(pills), composers: globalThis.mentionComposers } : {}),
    openScreen: (input) => opened.push({ screen: input }),
    openPanel: (panel, options) => opened.push({ panel, options }),
    rpc: (contract, input) => { opened.push({ rpc: contract.name, input: contract.input.parse(input) }); return rpc(contract.name, input); },
    subscribe(contract, input, onEvent) {
      contract.input.parse(input);
      subscriptions.set(contract.name, (event) => onEvent(contract.event.parse(event)));
      return () => subscriptions.delete(contract.name);
    },
  });
  return { transformers, renderers, screens, sidebar, badges, views, panels, newWorkspaceItems, opened, publish: (name, event) => act(() => subscriptions.get(name)(event)), cleanup };
}

const hex = (n) => n.toString(16).padStart(64, "0");
const id = (n) => `11111111-1111-4111-8111-${String(n).padStart(12, "0")}`;
const thread = (n) => ({
  root: hex(n), messages: 1, people: ["Taylor"], starter: null, participants: [],
  openable: true, lastAt: 100, lastAuthor: "Taylor", lastPreview: `Preview ${n}`,
});
const channel = (n, name, threads = []) => ({
  channel: id(n), name, directory: name, path: `/home/fixture/workspaces/${name}`, people: [], threads,
});
const quiet = channel(1, "quiet");
const payments = channel(2, "payments", [thread(1), thread(2)]);
const agents = channel(3, "agents", [thread(3)]);
const activity = { status: "live", error: null, refreshedAt: 100_000, channels: [quiet, payments, agents] };

// The image's daemon stays on one Paseo version while apps update ahead of it.
// CI runs this file with each supported app version's packages.
test("the Paseo app under test accepts this plugin's client bundle", async () => {
  const { assertPluginCompatibility } = await import(pathToFileURL(load.resolve("@getpaseo/protocol/plugin-requirements")).href);
  const { version } = JSON.parse(await readFile(join(prefix, "node_modules/@getpaseo/protocol/package.json"), "utf8"));
  const manifest = JSON.parse(await readFile(new URL("./channels/paseo-plugin.json", import.meta.url), "utf8"));
  // Before it runs a client bundle, an app checks requirements.app, or requirements.paseo without it.
  assertPluginCompatibility({ ...manifest, version, runtime: "app" });
  assert.equal(manifest.requirements.app, ">=0.16.2");
  assertPluginCompatibility({ ...manifest, version: "0.23.0", runtime: "app" });
  assert.throws(() => assertPluginCompatibility({ ...manifest, version: "0.23.0", runtime: "daemon" }));
});

const sidebarRows = (view) => view.root.findAllByType("SidebarRow").map(({ props }) => props);
const rendered = (view) => JSON.stringify(view.toJSON());
/** The text a rendered node shows, its nested texts joined. */
const textOf = (node) => typeof node === "string" ? node : node.children.map(textOf).join("");

test("the sidebar shows only decisions, never ordinary unread mentions", async (t) => {
  const app = fixture();
  const opened = [];
  const props = { theme, currentScreen: null, openScreen: (destination) => opened.push(destination) };
  const Mentions = app.sidebar.get("buzz-mentions").Component;
  assert.deepEqual([...app.sidebar.keys()], ["buzz-board", "team-workspaces", "buzz-mentions"]);
  assert.deepEqual([...app.screens.keys()], ["buzz-board", "inbox", "team-workspaces"]);
  assert.deepEqual([...app.badges.keys()], ["buzz-channel-activity"]);
  assert.deepEqual([...app.views.keys()], ["recent-workspaces"]);
  // No work board panel: OrderUp owns it. The only panel is People.
  assert.deepEqual([...app.panels.keys()], ["buzz-people"]);
  assert.equal(app.sidebar.get("buzz-mentions").title, "Decisions needed");
  assert.equal(app.screens.get("inbox").title({}), "Ghost Kitchen mentions");
  assert.equal(app.screens.get("inbox").title({ view: "decisions" }), "Decisions needed");
  let view;
  t.after(async () => {
    if (view) await act(() => view.unmount());
    app.cleanup();
  });
  await act(() => { view = create(React.createElement(Mentions, props)); });
  const labels = () => sidebarRows(view).map(({ label }) => label);
  assert.deepEqual(labels(), []);
  await app.publish("channels.activity", activity);
  assert.deepEqual(labels(), []);
  assert.doesNotMatch(rendered(view), /Ghost Kitchen channels|All channels|\d+ active/);
  const item = { type: "thread", channel: payments.channel, root_id: hex(1), latest_event_id: hex(2),
    latest_event_time: 100, mentioning_author: hex(3), mentioned_key: hex(4), preview: "Please check this", unread: true };
  for (const supported of [null, false, true]) {
    await app.publish("inbox.items", { status: "live", error: null, supported,
      items: Array.from({ length: 100 }, (_, index) => ({ ...item, root_id: hex(index + 1) })) });
    assert.deepEqual(labels(), []);
  }
  // First-time team setup stays in Paseo's New workspace menu.
  assert.ok(app.newWorkspaceItems.has("buzz-workspace-request"), "workspace creation stays in New workspace");
});

// The New workspace form, both the direct create and the approval request, is tested in
// test-workspace-create-client.mjs.

// Slice 1f (voltage/paseo-public-workspaces.md, "Finding threads"): the
// workspace row opens its thread, and needs-you goes to Ghost Kitchen mentions, whose
// screen also opens what a row asked for. There is no Ghost Kitchen channels screen.
const nowSecs = () => Math.floor(Date.now() / 1000);
const link = (channelId, root) => `buzz://message?channel=${channelId}&id=${root}`;
/** A live Paseo session of workspace `ws1` that recorded `root` of `channelId` as its thread. */
const session = (agentId, channelId, root, status = "running") => ({
  id: agentId, hostId: "host", workspaceId: "ws1", status, title: "Payments fix",
  lastActivityAt: new Date().toISOString(), metadata: { "buzz-channels.thread": link(channelId, root) },
});
/** An agent row by the reader rule: a fresh summary of a public owner in `state`, `age` seconds old. */
const summaryAgent = (n, state, owner, age = 30) => ({
  pubkey: hex(700 + n), name: `Agent ${n}`, owner, state, reason: "", source: "summary", at: nowSecs() - age, text: "",
});
const avery = { pubkey: hex(901), name: "Avery" };
const sam = { pubkey: hex(902), name: "Sam" };
const colorsFull = { ...theme.colors, border: "#ddd", surface0: "#fafafa", surface1: "#fff", surface2: "#eee", accent: "#00f", statusDanger: "#f00", statusWarning: "#fa0" };
const inboxFor = (Inbox, props) => React.createElement(Inbox, { theme: { colors: colorsFull }, params: {}, host: { id: "host", label: "Host" }, ...props });
const alerts = (view) => view.root.findAll((node) => node.props?.accessibilityRole === "alert" && node.type === "Text").map((node) => textOf(node));

test("the workspace row opens its thread's session through Ghost Kitchen mentions; a failure keeps Try again", async (t) => {
  let answer = async () => ({ agentId: "imported-1", imported: true });
  const app = fixture({ rpc: (name, input) => answer(name, input) });
  const Badge = app.badges.get("buzz-channel-activity").Component;
  const Inbox = app.screens.get("inbox").Component;
  const fresh = { ...thread(60), lastAt: nowSecs() - 60, rootPreview: "Fix the payments retry" };
  const work = { ...payments, threads: [fresh] };
  globalThis.paseoHost = { workspaces: { ws1: { id: "ws1", directory: work.path } }, agents: [session("agent-1", work.channel, fresh.root)] };
  const views = [];
  t.after(async () => {
    for (const view of views) await act(() => view.unmount());
    delete globalThis.paseoHost;
    app.cleanup();
  });
  const mount = async (element) => { let view; await act(() => { view = create(element); }); views.push(view); return view; };
  await app.publish("channels.activity", { ...activity, channels: [work] });
  const badge = await mount(React.createElement(Badge, { workspaceId: "ws1", host: { id: "host", label: "Host" }, theme }));
  const press = () => act(async () => { badge.root.findByType("Pressable").props.onPress({ stopPropagation() {} }); });
  const pressable = badge.root.findByType("Pressable");
  assert.equal(pressable.props.accessibilityRole, "link");
  assert.equal(pressable.props.accessibilityHint, "Opens this thread's session");
  assert.match(pressable.props.accessibilityLabel, /^Ghost Kitchen thread Running, .*: Payments fix$/);

  // With a session bound to the thread, the row opens that session through the Ghost Kitchen mentions screen.
  await press();
  assert.deepEqual(app.opened, [{ screen: { screenId: "inbox" } }]);
  const agentsOpened = [];
  const navigation = { openAgent: (input) => agentsOpened.push(input.agentId), openWorkspace() {} };
  const screen = await mount(inboxFor(Inbox, { navigation }));
  await act(async () => {});
  assert.deepEqual(agentsOpened, ["agent-1"]);
  assert.ok(!app.opened.some((entry) => entry.panel || entry.rpc), "no panel opens and no thread is imported");
  // Back on the screen later, the taken request does not open the session again.
  await act(async () => { screen.update(inboxFor(Inbox, { navigation, params: { again: true } })); });
  assert.deepEqual(agentsOpened, ["agent-1"]);

  // Without a session, it opens the thread as a session (`thread.open`); a failure stays with Try again.
  globalThis.paseoHost.agents = [];
  await app.publish("channels.activity", { ...activity, channels: [{ ...work }] });
  answer = async () => { throw new Error("no workspace for the channel"); };
  await press();
  assert.deepEqual(app.opened.at(-1), { rpc: "thread.open", input: { channel: work.channel, root: fresh.root, directory: "payments" } });
  assert.deepEqual(alerts(screen), ["Could not open “Fix the payments retry”: no workspace for the channel"]);
  assert.doesNotMatch(rendered(screen), /channel panel/);
  const button = (label) => screen.root.find((node) => node.type === "Pressable" && node.props.accessibilityLabel === label);
  answer = async () => ({ agentId: "imported-1", imported: true });
  await act(async () => { button("Try again to open Fix the payments retry").props.onPress(); });
  assert.deepEqual(agentsOpened, ["agent-1", "imported-1"]);
  assert.deepEqual(alerts(screen), []);
  assert.ok(!app.opened.some((entry) => entry.panel), "no channel panel opens");
});

test("only the newest open navigates, a stale request does not open later, and a late open after close goes nowhere", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: Date.parse("2026-12-12T12:00:00Z") });
  const pending = [];
  const app = fixture({ rpc: () => new Promise((resolve) => { pending.push(resolve); }) });
  const Badge = app.badges.get("buzz-channel-activity").Component;
  const Inbox = app.screens.get("inbox").Component;
  const older = { ...thread(70), lastAt: nowSecs() - 120, rootPreview: "Deploy plan" };
  const newer = { ...thread(71), lastAt: nowSecs() - 60, rootPreview: "Retry storm" };
  globalThis.paseoHost = { workspaces: { ws1: { id: "ws1", directory: payments.path } }, agents: [] };
  const agentsOpened = [];
  const navigation = { openAgent: (input) => agentsOpened.push(input.agentId), openWorkspace() {} };
  const views = [];
  t.after(async () => {
    for (const view of views) await act(() => view.unmount());
    delete globalThis.paseoHost;
    app.cleanup();
  });
  const mount = async (element) => { let view; await act(() => { view = create(element); }); views.push(view); return view; };
  const show = (threads) => app.publish("channels.activity", { ...activity, channels: [{ ...payments, threads }] });
  const badge = await mount(React.createElement(Badge, { workspaceId: "ws1", host: { id: "host", label: "Host" }, theme }));
  const press = () => act(async () => { badge.root.findByType("Pressable").props.onPress({ stopPropagation() {} }); });
  const screen = await mount(inboxFor(Inbox, { navigation }));

  // Two opens overlap and the older one finishes last: only the newer navigates.
  await show([older]);
  await press();
  await show([newer]);
  await press();
  assert.match(textOf(screen.root), /Opening “Retry storm”…/);
  await act(async () => { pending[1]({ agentId: "newer", imported: true }); });
  await act(async () => { pending[0]({ agentId: "older", imported: true }); });
  assert.deepEqual(agentsOpened, ["newer"]);

  // A request the screen did not take within 10 s does not apply when it mounts later.
  const views0 = views.length;
  await act(() => screen.unmount());
  views.splice(views.indexOf(screen), 1);
  await press();
  t.mock.timers.tick(10_001);
  await mount(inboxFor(Inbox, { navigation }));
  assert.equal(pending.length, 2, "the stale request opened nothing");
  assert.equal(views.length, views0);

  // An open that finishes after the screen closed takes the user nowhere.
  const late = views.at(-1);
  await press();
  assert.equal(pending.length, 3);
  await act(() => late.unmount());
  views.pop();
  await act(async () => { pending[2]({ agentId: "late", imported: true }); });
  assert.deepEqual(agentsOpened, ["newer"]);
});

test("needs-you reaches only the owner whose agent asks: two people with their own agents in one thread", async (t) => {
  const app = fixture();
  const Mentions = app.sidebar.get("buzz-mentions").Component;
  const Inbox = app.screens.get("inbox").Component;
  let view;
  t.after(async () => {
    if (view) await act(() => view.unmount());
    app.cleanup();
  });
  const meeting = { ...thread(80), rootPreview: "Pair on the payments outage", meeting: true,
    starter: avery, agents: [summaryAgent(1, "working", avery), summaryAgent(2, "stopped", sam)] };
  const as = (viewer, threads) => app.publish("channels.activity", { ...activity, ...(viewer ? { viewer: viewer.pubkey } : {}), channels: [{ ...payments, threads }] });
  await as(avery, [meeting]);
  await act(() => { view = create(React.createElement(React.Fragment, null,
    React.createElement(Mentions, { theme, currentScreen: null, openScreen: start }),
    inboxFor(Inbox, { navigation: { openAgent() {}, openWorkspace() {} } }))); });
  const label = () => sidebarRows(view)[0]?.label;
  const needsCards = () => view.root.findAll((node) => node.props?.testID === "buzz-inbox-needs-you" && typeof node.type === "string");
  assert.equal(label(), undefined);

  // Sam's agent waits on Sam, not on Avery: nothing reaches her inbox.
  const samAsks = { ...meeting, agents: [summaryAgent(1, "working", avery), summaryAgent(2, "needs-you", sam)] };
  await as(avery, [samAsks]);
  assert.equal(label(), undefined);
  assert.equal(needsCards().length, 0);
  // On Sam's daemon the same thread needs him.
  await as(sam, [samAsks]);
  assert.equal(label(), "1 decision needed");
  assert.equal(needsCards().length, 1);

  // Avery's own agent waits on her.
  const averyAsks = { ...meeting, agents: [summaryAgent(1, "needs-you", avery), summaryAgent(2, "stopped", sam)] };
  await as(avery, [averyAsks]);
  assert.equal(label(), "1 decision needed");
  assert.match(textOf(needsCards()[0]), /Avery's agent Agent 1 is waiting on a decision/);

  // A snapshot without a viewer (an older daemon) routes nothing.
  await as(null, [averyAsks]);
  assert.equal(label(), undefined);
  assert.equal(needsCards().length, 0);
});

test("one decision opens its thread once, multiple decisions list only the waiting threads", async (t) => {
  const app = fixture({ rpc: async () => ({ agentId: "waiting", imported: true }) });
  const opened = [], agents = [];
  const props = { theme, currentScreen: null, openScreen: (input) => opened.push(input) };
  const bar = app.sidebar.get("buzz-mentions").Component;
  const screen = app.screens.get("inbox").Component;
  const ask = { ...thread(31), rootPreview: "Choose the branch", agents: [summaryAgent(1, "needs-you", sam)] };
  const second = { ...ask, root: hex(32), rootPreview: "Confirm the release" };
  const update = (threads) => app.publish("channels.activity", { ...activity, viewer: sam.pubkey, channels: [{ ...payments, threads }] });
  const navigation = { openAgent: ({ agentId }) => agents.push(agentId) };
  let view, page;
  t.after(async () => { await act(() => { view?.unmount(); page?.unmount(); }); app.cleanup(); });
  await update([ask, second]);
  await act(() => { view = create(React.createElement(bar, props)); });
  await act(() => sidebarRows(view)[0].onPress());
  assert.deepEqual(opened, [{ screenId: "inbox", params: { view: "decisions" } }]);
  await app.publish("inbox.items", { status: "live", error: null, supported: true, items: [{
    type: "thread", channel: payments.channel, root_id: hex(33), latest_event_id: hex(34),
    latest_event_time: 100, mentioning_author: hex(3), mentioned_key: hex(4), preview: "Unrelated mention", unread: true,
  }] });
  await act(() => {
    view.update(React.createElement(bar, { ...props, currentScreen: opened[0] }));
    page = create(inboxFor(screen, { navigation, params: opened[0].params }));
  });
  assert.equal(sidebarRows(view)[0].active, true);
  assert.match(rendered(page), /Choose the branch/);
  assert.match(rendered(page), /Confirm the release/);
  assert.doesNotMatch(rendered(page), /Unrelated mention|Unread,/);
  await update([ask]);
  assert.deepEqual(agents, []);
  await act(async () => { sidebarRows(view)[0].onPress(); });
  assert.deepEqual(app.opened, [{ rpc: "thread.open", input: { channel: payments.channel, root: ask.root } }]);
  assert.deepEqual(agents, ["waiting"]);
  await update([]);
  assert.deepEqual(sidebarRows(view), []);
});

test("the sidebar counts only decisions while the inbox still merges mentions by thread", async (t) => {
  const { personColor } = await import("./channels/shared/colors.mjs");
  const app = fixture({ rpc: async () => ({ agentId: "imported-3", imported: true }) });
  const Mentions = app.sidebar.get("buzz-mentions").Component;
  const Inbox = app.screens.get("inbox").Component;
  const agentsOpened = [];
  const navigation = { openAgent: (input) => agentsOpened.push(input.agentId), openWorkspace() {} };
  let view;
  t.after(async () => {
    if (view) await act(() => view.unmount());
    app.cleanup();
  });
  const decide = { ...thread(90), rootPreview: "Choose the retry budget", agents: [summaryAgent(3, "needs-you", sam), summaryAgent(4, "working", avery)] };
  const both = { ...thread(91), rootPreview: "Rollback window", agents: [summaryAgent(5, "needs-you", sam)] };
  // A decision asked more than a day ago is not fresh, nor is one dated past the clock skew; a paused thread's question still waits.
  const old = { ...thread(92), rootPreview: "Old question", agents: [summaryAgent(6, "needs-you", sam, 86_401)] };
  const future = { ...thread(89), rootPreview: "Future question", agents: [summaryAgent(8, "needs-you", sam, -120)] };
  const paused = { ...thread(93), rootPreview: "Paused question", paused: avery, agents: [summaryAgent(7, "needs-you", sam, 120)] };
  // Avery's agent waits on Avery, not on the viewer Sam.
  const theirs = { ...thread(88), rootPreview: "Avery's question", agents: [summaryAgent(9, "needs-you", avery)] };
  const plain = { ...thread(94), rootPreview: "Just chatting" };
  const work = { ...payments, threads: [decide, both, old, future, paused, theirs, plain] };
  const page = () => React.createElement(React.Fragment, null,
    React.createElement(Mentions, { theme, currentScreen: null, openScreen: start }),
    inboxFor(Inbox, { navigation }));
  // The same channel bound to two workspaces lists each thread once. Sam is the viewer: this daemon's owner.
  const asSam = (channels) => app.publish("channels.activity", { ...activity, viewer: sam.pubkey, channels });
  await asSam([work, { ...work, directory: "other" }]);
  await act(() => { view = create(page()); });
  // Without inbox support, the needs-you threads still count.
  assert.deepEqual(sidebarRows(view).map((row) => row.label), ["3 decisions needed"]);

  const cards = () => view.root.findAll((node) => ["buzz-inbox-needs-you", "buzz-inbox-card"].includes(node.props?.testID) && typeof node.type === "string");
  assert.deepEqual(cards().map((node) => [node.props.testID, textOf(node.find((child) => child.props?.accessibilityRole === "header"))]), [
    ["buzz-inbox-needs-you", "Choose the retry budget"],
    ["buzz-inbox-needs-you", "Rollback window"],
    ["buzz-inbox-needs-you", "Paused question"],
  ]);
  const line = (card) => card.find((node) => node.props?.testID === "buzz-inbox-needs-you-line" && node.type === "Text");
  assert.equal(textOf(line(cards()[0])), "Sam's agent Agent 3 is waiting on a decision");
  assert.equal(line(cards()[0]).find((node) => node.type === "Text" && node.props.style?.fontWeight === "600").props.style.color,
    personColor(sam.pubkey, colorsFull));
  assert.match(rendered(view), /"Needs your attention"/);
  // A needs-you card opens its thread and cannot be marked read: it clears when the agent reports another state.
  const buttons = (card) => card.findAll((node) => node.type === "Pressable").map((node) => node.props.accessibilityLabel);
  assert.deepEqual(buttons(cards()[0]), ["Open thread: Choose the retry budget in #payments"]);
  await act(async () => { cards()[0].find((node) => node.type === "Pressable").props.onPress(); });
  assert.deepEqual(app.opened.at(-1), { rpc: "thread.open", input: { channel: work.channel, root: decide.root } });
  assert.deepEqual(agentsOpened, ["imported-3"]);

  // A mention of a needs-you thread is one card that says both, and counts once.
  const item = { type: "thread", channel: work.channel, root_id: both.root, latest_event_id: hex(95),
    latest_event_time: 100, mentioning_author: hex(3), mentioned_key: hex(4), preview: "Can you look?", unread: false };
  await app.publish("inbox.items", { status: "live", error: null, supported: true, items: [item, { ...item, root_id: hex(96), latest_event_id: hex(97), unread: true }] });
  assert.equal(sidebarRows(view).at(-1).label, "3 decisions needed");
  const merged = cards().find((node) => node.props.testID === "buzz-inbox-card" && /Rollback window/.test(textOf(node)));
  assert.equal(textOf(line(merged)), "Sam's agent Agent 5 is waiting on a decision");
  assert.equal(cards().filter((node) => /Rollback window/.test(textOf(node))).length, 1);
  const unreadFilter = view.root.find((node) => node.type === "Pressable" && /^Unread, /.test(node.props.accessibilityLabel ?? ""));
  assert.equal(unreadFilter.props.accessibilityLabel, "Unread, 4 threads");

  // When the agents report another state, the threads leave the inbox.
  await asSam([{ ...work, threads: [plain, { ...decide, agents: [summaryAgent(3, "working", sam)] }] }]);
  assert.equal(view.root.findAll((node) => node.props?.testID === "buzz-inbox-needs-you" && typeof node.type === "string").length, 0);
  assert.deepEqual(sidebarRows(view), []);
});

test("Ghost Kitchen mentions renders again each minute: a decision that turns a day old leaves without a new snapshot", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval", "Date"], now: Date.parse("2026-12-12T12:00:00Z") });
  const app = fixture();
  const Mentions = app.sidebar.get("buzz-mentions").Component;
  let view;
  t.after(async () => {
    if (view) await act(() => view.unmount());
    app.cleanup();
  });
  // Fresh for 30 s more: a decision stops counting after a day.
  const asks = { ...thread(30), agents: [summaryAgent(1, "needs-you", sam, 86_370)] };
  await app.publish("channels.activity", { ...activity, viewer: sam.pubkey, channels: [{ ...payments, threads: [asks] }] });
  await act(() => { view = create(React.createElement(Mentions, { theme, currentScreen: null, openScreen: start })); });
  assert.equal(sidebarRows(view)[0].label, "1 decision needed");
  // A minute passes and the subscription stays quiet: no snapshot is published.
  await act(() => { t.mock.timers.tick(60_000); });
  assert.deepEqual(sidebarRows(view), []);
});

test("the inbox hides Reply and says Read-only in a channel where the viewer cannot post", async (t) => {
  const app = fixture();
  const Inbox = app.screens.get("inbox").Component;
  let view;
  t.after(async () => {
    if (view) await act(() => view.unmount());
    app.cleanup();
  });
  const item = { type: "thread", channel: payments.channel, root_id: hex(94), latest_event_id: hex(95),
    latest_event_time: 100, mentioning_author: hex(3), mentioned_key: sam.pubkey, preview: "Can you look?", unread: true };
  const mount = async (canPost) => {
    if (view) await act(() => view.unmount());
    await app.publish("channels.activity", { ...activity, viewer: sam.pubkey, channels: [{ ...payments, ...(canPost === undefined ? {} : { canPost }), threads: [thread(94)] }] });
    await app.publish("inbox.items", { status: "live", error: null, supported: true, items: [item] });
    await act(() => { view = create(inboxFor(Inbox, { navigation: { openAgent() {}, openWorkspace() {} } })); });
    await act(async () => { view.root.find((node) => node.type === "Pressable" && /^Show /.test(node.props.accessibilityLabel ?? "")).props.onPress(); });
    return {
      reply: view.root.findAll((node) => node.type === "Pressable" && /^Reply/.test(textOf(node))).length,
      note: view.root.findAll((node) => node.props?.testID === "buzz-inbox-read-only" && typeof node.type === "string").map(textOf),
    };
  };
  assert.deepEqual(await mount(false), { reply: 0, note: ["Read-only in this channel"] });
  assert.deepEqual(await mount(true), { reply: 1, note: [] });
  // An unknown role hides nothing: the relay stays the authority.
  assert.deepEqual(await mount(undefined), { reply: 1, note: [] });
});

test("at phone width the inbox's buttons keep a 44-point target", async (t) => {
  const app = fixture({ rpc: async () => { throw new Error("offline"); } });
  const Badge = app.badges.get("buzz-channel-activity").Component;
  const Inbox = app.screens.get("inbox").Component;
  const fresh = { ...thread(60), lastAt: nowSecs() - 60, rootPreview: "Fix the payments retry", agents: [summaryAgent(1, "needs-you", sam)] };
  globalThis.paseoHost = { workspaces: { ws1: { id: "ws1", directory: payments.path } }, agents: [] };
  const views = [];
  t.after(async () => {
    for (const view of views) await act(() => view.unmount());
    delete globalThis.paseoHost;
    app.cleanup();
  });
  const mount = async (element) => { let view; await act(() => { view = create(element); }); views.push(view); return view; };
  await app.publish("channels.activity", { ...activity, viewer: sam.pubkey, channels: [{ ...payments, threads: [fresh] }] });
  await app.publish("inbox.items", { status: "live", error: null, supported: true, items: [] });
  const badge = await mount(React.createElement(Badge, { workspaceId: "ws1", host: { id: "host", label: "Host" }, theme }));
  const screen = await mount(inboxFor(Inbox, { navigation: { openAgent() {}, openWorkspace() {} }, layout: { compact: true, platform: "ios" } }));
  await act(async () => { badge.root.findByType("Pressable").props.onPress({ stopPropagation() {} }); });
  const height = (node) => [typeof node.props.style === "function" ? node.props.style({ pressed: false }) : node.props.style].flat()
    .reduce((min, style) => style?.minHeight ?? min, undefined);
  const buttons = screen.root.findAll((node) => node.type === "Pressable");
  assert.deepEqual(buttons.map((node) => node.props.accessibilityLabel),
    ["Try again to open Fix the payments retry", "All, 1 thread", "Unread, 1 thread", "Open thread: Fix the payments retry in #payments"]);
  assert.deepEqual(buttons.map(height), [44, 44, 44, 44]);
});

test("new task drafts, retries one save and keeps implementation disabled", async () => {
  const requests = [];
  const { IntakeForm } = load(output);
  let ui;
  await act(async () => {
    ui = create(React.createElement(IntakeForm, {
      theme, route: { channel: "pilot", root: "thread" },
      access: { canCreate: true, project: "DEMO", repository: "example/demo", branch: "main" },
      draft: async () => ({ title: "Recover", text: "Verify bytes", refs: [] }),
      apply: async (input) => {
        requests.push(input);
        if (requests.length === 1) throw new Error("Try again");
        return { identifier: "DEMO-1" };
      },
    }));
  });
  const button = (name) => ui.root.findByProps({ accessibilityLabel: name });
  assert.ok(button("Save to backlog").props.disabled);
  await act(async () => button("Draft from conversation").props.onPress());
  assert.equal(button("Title").props.value, "Recover");
  await act(async () => button("Title").props.onChangeText("界".repeat(100)));
  assert.ok(button("Save to backlog").props.disabled);
  await act(async () => button("Title").props.onChangeText("Recover"));
  assert.equal(requests.length, 0);
  await act(async () => button("Save to backlog").props.onPress());
  await act(async () => button("Retry same request").props.onPress());
  assert.equal(requests.length, 2);
  assert.deepEqual(requests[0], requests[1]);
  assert.equal(requests[0].action, "create-issue");
  assert.ok(button("Queue for implementation").props.disabled);
  assert.equal(ui.root.findAllByProps({ accessibilityLabel: "Signed handoff event ID" }).length, 0);
  await act(async () => ui.unmount());
});

test("missing issue stays editable and a plan cannot be used for progress", async () => {
  const { IntakeForm } = load(output);
  let ui;
  await act(async () => {
    ui = create(React.createElement(IntakeForm, {
      theme, route: { channel: "pilot", root: "thread" },
      access: { canCreate: true, project: "DEMO" },
      apply: async () => ({ invalidReference: true }),
    }));
  });
  const button = (name) => ui.root.findByProps({ accessibilityLabel: name });
  await act(async () => button("More options").props.onPress());
  await act(async () => button("Post update").props.onPress());
  await act(async () => button("Issue").props.onChangeText("DEMO-PLAN-2"));
  await act(async () => button("Summary").props.onChangeText("Checked"));
  assert.ok(button("Post update").props.disabled);
  await act(async () => button("Issue").props.onChangeText("DEMO-3"));
  await act(async () => button("Post update").props.onPress());
  assert.equal(button("Issue").props.editable, true);
  await act(async () => ui.unmount());
});

test("a fixture can retry access on the mounted thread while an opted-out host never probes", async () => {
  const channel = "11111111-1111-4111-8111-111111111111";
  globalThis.taskAgent = { provider: "buzz-threads", metadata: {
    "buzz-channels.thread": "buzz://message?channel=" + channel + "&id=" + "b".repeat(64),
  } };
  try {
    for (const available of [false, true]) {
      let probes = 0, Pill, ui;
      load(output).contributeLificIntake({
        addComposerPillItem(item) { Pill = item.Component; },
        async rpc(contract) {
          if (contract.name === "lific.intake.fixture") return { available };
          if (++probes === 1) throw new Error("Offline");
          return { enabled: true, canCreate: true, project: "DEMO" };
        },
      }, () => ({ viewer: "a".repeat(64), status: "live", refreshedAt: Date.now(), channels: [{ channel, canPost: true }] }));
      await act(async () => { ui = create(React.createElement(Pill, { agentId: "thread" })); });
      if (available) {
        await act(async () => ui.root.findByProps({ label: "Retry project access" }).props.onPress());
        assert.ok(ui.root.findByProps({ label: "+ New task" }));
        assert.equal(probes, 2);
      } else {
        assert.equal(probes, 0);
        assert.equal(ui.toJSON(), null);
      }
      await act(async () => ui.unmount());
    }
  } finally { delete globalThis.taskAgent; }
});

test("registered footer retains an uncertain save across activity loss only for the original viewer", async () => {
  const channel = "11111111-1111-4111-8111-111111111111";
  globalThis.taskAgent = { provider: "buzz-threads", metadata: {
    "buzz-channels.thread": "buzz://message?channel=" + channel + "&id=" + "b".repeat(64),
  } };
  let Footer, ui, probes = 0;
  const requests = [];
  const activity = { viewer: "a".repeat(64), status: "live", refreshedAt: Date.now(), channels: [{ channel, canPost: true }] };
  try {
    load(output).contributeLificIntake({
      addChatFooterItem(item) { Footer = item.Component; },
      async rpc(contract, input) {
        if (contract.name === "lific.intake.fixture") return { available: true };
        if (contract.name === "lific.intake.access") {
          probes++;
          return { enabled: true, canCreate: true, project: "DEMO" };
        }
        assert.equal(contract.name, "lific.intake.apply");
        requests.push(input);
        if (requests.length === 1 || requests.length === 3) throw new Error("Lost receipt");
        if (Date.now() / 1000 - Number(input.request.split("/")[1]) > 43200) {
          throw new Error("Invalid or expired intake request.");
        }
        return { identifier: "DEMO-1" };
      },
    }, () => activity);
    const render = () => React.createElement(Footer, { agentId: "thread", theme });
    const refresh = async (change) => {
      Object.assign(activity, change);
      await act(async () => ui.update(render()));
    };
    const field = (name) => ui.root.findByProps({ accessibilityLabel: name });
    await act(async () => { ui = create(render()); });
    await act(async () => field("+ New task").props.onPress());
    await act(async () => field("Title").props.onChangeText("Recover"));
    await act(async () => field("Scope and acceptance criteria").props.onChangeText("Verify bytes"));
    await act(async () => field("Save to backlog").props.onPress());
    await refresh({ status: "stale" });
    assert.equal(ui.toJSON(), null);
    await refresh({ status: "live" });
    assert.equal(probes, 2);
    await refresh({ viewer: "c".repeat(64) });
    await act(async () => field("+ New task").props.onPress());
    assert.equal(field("Title").props.value, "");
    await refresh({ viewer: "a".repeat(64) });
    await act(async () => field("+ New task").props.onPress());
    assert.equal(field("Title").props.value, "Recover");
    assert.equal(field("Title").props.editable, false);
    assert.equal(requests.length, 1);
    await act(async () => field("Retry same request").props.onPress());
    assert.ok(requests[0].request);
    assert.deepEqual(requests[1], requests[0]);
    await refresh({ status: "stale" });
    await refresh({ status: "live" });
    assert.equal(field("Title").props.value, "");

    await act(async () => field("Title").props.onChangeText("Overnight"));
    await act(async () => field("Scope and acceptance criteria").props.onChangeText("Verify receipt"));
    await act(async () => field("Save to backlog").props.onPress());
    const now = Date.now;
    try {
      Date.now = () => now() + 13 * 3600_000;
      await refresh({ status: "stale" });
      await refresh({ status: "live", refreshedAt: Date.now() });
      await act(async () => field("Retry same request").props.onPress());
      assert.deepEqual(requests[3], requests[2]);
      await act(async () => field("I checked Lific and the thread. Clear request").props.onPress());
      assert.equal(field("Title").props.value, "");
      await refresh({ status: "stale" });
      await refresh({ status: "live" });
      assert.equal(field("Title").props.editable, true);
      assert.ok(field("Save to backlog").props.disabled);
      assert.equal(requests.length, 4);
    } finally { Date.now = now; }
  } finally {
    if (ui) await act(async () => ui.unmount());
    delete globalThis.taskAgent;
  }
});

test("an assistant action opens an existing relay thread only on demand, with private retry errors", async (t) => {
  const entry = join(dir, "tool.cjs");
  await build({ entryPoints: [join(import.meta.dirname, "channels/server/worker-chat.ts")],
    outfile: entry, bundle: true, platform: "node", nodePaths: [join(prefix, "node_modules")] });
  let hook;
  load(entry).registerWorkerChat({ addHook(name, fn) { assert.equal(name, "agent.open.before"); hook = fn; } }, async (parent, launch) => parent === "parent" && launch === hex(7) ? route : null);
  const request = { provider: "codex", purpose: "interactive", tools: [] };
  assert.equal(await hook({ request: { ...request, purpose: "history" } }), undefined);
  assert.equal(await hook({ request: { ...request, provider: "buzz-threads" } }), undefined);
  const [tool] = (await hook({ request })).tools;
  assert.equal(tool.name, "show_worker_chat");
  const route = { channel: id(3), root: hex(42) };
  const data = tool.input.parse({ ...route, title: "Download work" });
  assert.throws(() => tool.input.parse({ ...data, title: route.root }));
  assert.throws(() => tool.input.parse({ ...data, root: "bad" }));
  let item;
  const context = { agent: { id: "parent" }, paseo: { agents: { ref(parent) {
    assert.equal(parent, "parent");
    return { timeline: { append(row) { item = row; } } };
  } } } };
  await tool.execute(data, context);
  assert.deepEqual(item.data, data);
  assert.equal((await tool.execute({ launch: hex(7), title: data.title }, { ...context, agent: { id: "other" } })).isError, true);
  item = null;
  await tool.execute({ launch: hex(7), title: data.title }, context);
  assert.deepEqual(item.data, data);
  let denied = true;
  const app = fixture({ rpc: async (name, input) => {
    assert.equal(name, "thread.open");
    assert.deepEqual(input, { ...route, worker: true });
    if (denied) throw new Error("denied " + route.channel);
    return { agentId: "thread-session", imported: false };
  } });
  const renderer = app.renderers.get(item.kind);
  renderer.schema.parse(item.data);
  let card, screen;
  const opened = [];
  const navigation = { openAgent: ({ agentId }) => opened.push(agentId) };
  t.after(async () => { await act(() => { card?.unmount(); screen?.unmount(); }); app.cleanup(); });
  await act(() => { card = create(React.createElement(renderer.Component, { item, theme })); });
  assert.deepEqual(app.opened, []);
  const button = card.root.findByType("Pressable");
  assert.equal(button.props.href, undefined);
  assert.equal(button.props.accessibilityLabel, "Open worker chat");
  await act(() => button.props.onPress());
  await act(() => { screen = create(inboxFor(app.screens.get("inbox").Component, { navigation })); });
  assert.deepEqual(opened, []);
  assert.match(alerts(screen)[0], /workspace access/);
  assert.ok(!rendered(screen).includes(route.channel));
  denied = false;
  await act(() => screen.root.findByProps({ accessibilityLabel: "Try again to open Download work" }).props.onPress());
  await act(() => button.props.onPress());
  assert.deepEqual(opened, ["thread-session", "thread-session"]);
});

test("a verified child opens in Paseo even before the bridge records its thread", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const entry = join(dir, "navigation.cjs");
  await build({ entryPoints: [join(import.meta.dirname, "channels/server/worker-chat.ts")],
    outfile: entry, bundle: true, platform: "node", nodePaths: [join(prefix, "node_modules")] });
  const handlers = new Map(), checked = [];
  const owner = hex(1);
  const command = ["buzz", "acp-bridge", "--agent", hex(2), "--owner", owner];
  let role = null;
  const lifetime = new AbortController();
  let joins = 0, onLookup, confirmed = false;
  load(entry).registerChatNavigation({
    handle(contract, run) { handlers.set(contract.name, run); },
  }, owner, async (channel) => {
    checked.push(channel);
    return channel === id(1) ? "member" : role;
  }, async () => { joins++; return { agentId: "child", imported: false }; },
  async () => { onLookup?.(); return { builder: { extends: "acp", command } }; }, lifetime.signal,
  async () => (child, url, prompt) => confirmed && child === "child" && url === link(id(3), hex(42)) && prompt === hex(88));
  const invoke = (name, input) => handlers.get(name)(input, { paseo: globalThis.paseoHost });
  const app = fixture({ rpc: invoke });
  const child = { id: "child", provider: "builder", labels: { "paseo.parent-agent-id": "parent" }, metadata: {} };
  const worker = { childId: child.id, parentId: "parent" };
  await assert.rejects(invoke("thread.open", { worker: true, channel: id(3), root: hex(42) }), /access/);
  assert.equal(joins, 0, "owner absent stops the RPC before thread lookup or import");
  const noop = () => () => {};
  globalThis.paseoHost = { agents: { ref: () => ({ subscribe: noop, refresh: async () => ({ agent: child }), timeline: {
    subscribe: noop, refetch: async () => ({ agent: child, entries: [] }),
  } }) } };
  const opened = [];
  let card, screen;
  t.after(async () => {
    await act(() => { card?.unmount(); screen?.unmount(); });
    app.cleanup();
    delete globalThis.paseoHost;
  });
  const item = { data: { childId: "child", label: "Builder", title: "Downloads" } };
  await act(() => { card = create(React.createElement(app.renderers.get("buzz-handoff").Component,
    { agentId: "parent", theme, item })); });
  await act(async () => { t.mock.timers.tick(1200); });
  await act(() => card.root.findByProps({ accessibilityLabel: "Open worker chat" }).props.onPress());
  const navigation = { openAgent: ({ agentId }) => opened.push(agentId) };
  await act(() => { screen = create(inboxFor(app.screens.get("inbox").Component, { navigation })); });
  assert.deepEqual(opened, ["child"]);
  assert.deepEqual(app.opened, [{ screen: { screenId: "inbox" } }, { rpc: "worker.open", input: worker }]);
  onLookup = () => { child.metadata["buzz-channels.thread"] = link(id(3), hex(42)); };
  await assert.rejects(invoke("worker.open", worker), /access/);
  assert.equal(checked.at(-1), id(3), "a first binding during provider lookup requires a new roster check");
  onLookup = undefined;
  const permission = { agentId: child.id, provider: child.provider, channel: id(3), root: hex(42) };
  const verify = input => invoke("channel.worker-mention-role", input);
  assert.deepEqual(await verify(permission), { role: null });
  role = "member";
  assert.deepEqual(await verify(permission), { role: "member" });
  assert.deepEqual(await verify({ ...permission, root: hex(43) }), { role: null });
  onLookup = () => { child.metadata["buzz-channels.thread"] = link(id(3), hex(43)); };
  assert.deepEqual(await verify(permission), { role: null }, "route changed while verifying provider");
  onLookup = undefined;
  child.metadata["buzz-channels.thread"] = link(id(3), hex(42));
  child.background = true;
  assert.deepEqual(await verify(permission), { role: null });
  delete child.background;
  role = null;
  delete child.metadata["buzz-channels.thread"];
  command.push("--channel", id(3));
  await assert.rejects(invoke("worker.open", worker), /access/);
  assert.equal(checked.at(-1), id(3), "fixed provider channel checked even before a root");
  command.splice(-2);
  child.labels["paseo.parent-agent-id"] = "other";
  await act(() => card.root.findByProps({ accessibilityLabel: "Open worker chat" }).props.onPress());
  assert.deepEqual(opened, ["child"]);
  assert.match(alerts(screen)[0], /try again/);
  child.labels["paseo.parent-agent-id"] = "parent";
  child.metadata["buzz-channels.channel"] = id(1);
  child.metadata["buzz-channels.thread"] = link(id(3), hex(42));
  const stale = { ...worker, expected: { channel: id(1), root: hex(10) } };
  await assert.rejects(invoke("worker.open", stale), /access/);
  assert.equal(checked.at(-1), id(3), "fresh record wins over stale hint and cached card");
  const retry = () => act(() => screen.root.findByProps({ accessibilityLabel: "Try again to open Downloads" }).props.onPress());
  await retry();
  assert.deepEqual(opened, ["child"]);
  assert.equal(checked.at(-1), id(3));
  role = "guest";
  await assert.rejects(invoke("worker.open", stale), /changed/);
  await retry();
  await assert.rejects(invoke("thread.open", { worker: true, channel: id(1), root: hex(10) }), /changed/);
  assert.equal((await invoke("thread.open", { worker: true, channel: id(3), root: hex(42) })).agentId, "child");
  // A confirmed startup failure can outlast the bridge's last link write.
  const originalRef = globalThis.paseoHost.agents.ref;
  delete child.metadata["buzz-channels.thread"];
  globalThis.paseoHost.agents.ref = () => ({ timeline: { refetch: async () => ({ agent: child, entries: [{
    turnId: "failed", item: { type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${id(3)}:${hex(42)}:${hex(88)}` },
  }] }) } });
  const original = { worker: true, channel: id(3), root: hex(42) };
  await assert.rejects(invoke("thread.open", original), /unavailable/);
  confirmed = true;
  role = null;
  await assert.rejects(invoke("thread.open", original), /access/);
  role = "guest";
  assert.equal((await invoke("thread.open", original)).agentId, "child");
  assert.equal((await invoke("worker.open", worker)).agentId, "child");
  confirmed = false;
  globalThis.paseoHost.agents.ref = originalRef;
  child.metadata["buzz-channels.thread"] = link(id(3), hex(42));
  // /fresh has switched the live turn, but the recorder still points to A.
  const next = { channel: id(1), root: hex(10) };
  const old = { channel: id(3), root: hex(42) };
  const row = { turnId: "fresh", item: { type: "tool_call", status: "completed",
    metadata: { title: "Buzz thread" }, callId: `buzz-thread:${next.root}`,
    detail: { type: "unknown", output: { url: link(next.channel, next.root) } } } };
  child.activeTurn = { turnId: "fresh" };
  let epoch = "one", reads = 0, endless = false;
  const activity = Array.from({ length: 50 }, () => ({ turnId: "fresh", item: { type: "activity" } }));
  globalThis.paseoHost.agents.ref = () => ({ timeline: { async refetch({ direction, cursor, limit }) {
    reads++;
    const end = direction === "tail" ? 51 : cursor.seq;
    const start = end - limit;
    return { agent: child, epoch: direction === "tail" ? "one" : epoch,
      entries: endless ? activity : [row, ...activity].slice(Math.max(0, start), end),
      startCursor: { seq: start }, hasOlder: endless || start > 0 };
  } } });
  const direct = (route) => invoke("thread.open", { worker: true, ...route });
  const before = checked.length;
  const batch = await Promise.all(Array.from({ length: 24 }, () => direct(next)));
  assert.ok(batch.every((result) => result.agentId === "child"));
  assert.equal(checked.length, before + 1, "concurrent opens share a roster read");
  await Promise.all(Array.from({ length: 24 }, () => invoke("worker.open", { ...worker, expected: next })));
  assert.equal(checked.length, before + 2, "concurrent child opens also share one roster read");
  const burst = await Promise.allSettled(Array.from({ length: 12 }, (_, i) => direct({ channel: id(1), root: hex(i + 100) })));
  assert.equal(burst.filter((x) => x.status === "rejected" && /busy/.test(x.reason.message)).length, 8);
  assert.equal(checked.length, before + 6, "overflow is rejected before starting any roster process");
  await assert.rejects(direct(old), /changed/);
  for (let n = 0; n < 2; n++) {
    assert.equal((await invoke("worker.open", { ...worker, expected: next })).agentId, "child");
    assert.equal((await direct(next)).agentId, "child");
  }
  epoch = "reset";
  await assert.rejects(direct(old), /unavailable/);
  epoch = "one";
  endless = true;
  reads = 0;
  await assert.rejects(direct(old), /unavailable/);
  assert.ok(reads <= 8);
  endless = false;
  child.activeTurn = { turnId: "follow" };
  activity[0] = { turnId: "follow", item: { type: "user_message", text: "Any progress?" } };
  // A plain retry after a failed /fresh cannot confirm the previous root.
  await assert.rejects(direct(next), /unavailable/);
  child.provider = "buzz-threads";
  assert.equal((await direct(next)).agentId, "child", "thread-mode follow-up uses the confirmed link");
  activity[0].item.text = "/fresh retry";
  await assert.rejects(direct(next), /unavailable/);
  activity[0].item.text = "Any progress?";
  child.provider = "builder";
  const signed = (route) => ({ turnId: "follow", item: { type: "tool_call", status: "completed",
    metadata: { title: "Buzz prompt signed" }, callId: `buzz-thread:signed:${route.channel}:${route.root}:${hex(88)}` } });
  activity[1] = signed(next);
  assert.equal((await direct(next)).agentId, "child");
  activity[0].item.text = "/fresh ordinary reply";
  child.metadata["buzz-channels.thread"] = link(old.channel, old.root);
  assert.equal((await direct(next)).agentId, "child");
  activity[0].item.text = "Any progress?";
  activity[1] = signed(old);
  await assert.rejects(direct(next), /unavailable/);
  child.activeTurn = null;
  await assert.rejects(direct(next), /unavailable/);
  activity[1] = { turnId: "failed", item: { type: "user_message", text: "/fresh restart" } };
  await assert.rejects(direct(next), /unavailable/);
  activity[1] = { turnId: "follow", item: { type: "activity" } };
  child.metadata["buzz-channels.thread"] = link(next.channel, next.root);
  await assert.rejects(direct(old), /changed/);
  assert.equal((await direct(next)).agentId, "child");
  globalThis.paseoHost.agents.ref = () => ({ timeline: { refetch: async () => ({ agent: child, entries: [] }) } });
  delete child.metadata["buzz-channels.thread"];
  child.persistence = { provider: "builder", sessionId: id(2) };
  await assert.rejects(invoke("thread.open", { worker: true, channel: id(1), root: hex(10) }), /changed/);
  child.activeTurn = { turnId: "follow" };
  const refetch = async () => ({ agent: child, entries: [signed(next)] });
  globalThis.paseoHost.agents.ref = () => ({ subscribe: noop, timeline: { subscribe: noop, refetch } });
  assert.equal((await invoke("worker.open", worker)).agentId, "child");
  assert.equal(checked.at(-1), next.channel);
  await assert.rejects(direct(next), /changed/);
  child.activeTurn = null;
  child.metadata["buzz-channels.thread"] = link(old.channel, old.root);
  globalThis.paseoHost.agents.ref = () => ({ subscribe: noop, timeline: { subscribe: noop, refetch: async () => ({ agent: child, entries: [] }) } });
  await act(() => card.unmount());
  await act(() => { card = create(React.createElement(app.renderers.get("buzz-handoff").Component,
    { agentId: "parent", theme, item })); });
  await act(async () => { t.mock.timers.tick(1200); });
  child.metadata["buzz-channels.thread"] = link(next.channel, next.root);
  await act(() => card.root.findByProps({ accessibilityLabel: "Open worker chat" }).props.onPress());
  assert.deepEqual(opened, ["child", "child"]);
  await act(() => screen.root.findByProps({ accessibilityLabel: "Open current worker chat for Downloads" }).props.onPress());
  assert.deepEqual(opened, ["child", "child", "child"]);
  assert.equal(checked.at(-1), next.channel);

  // Both RPCs release slots even when the daemon never replies.
  let started;
  globalThis.paseoHost.agents.ref = () => ({ timeline: { refetch: () => new Promise(() => started()) } });
  for (const open of [() => direct(next), () => invoke("worker.open", worker)]) {
    const ready = new Promise((resolve) => { started = resolve; });
    const stalled = open();
    await ready;
    t.mock.timers.tick(10_001);
    await assert.rejects(stalled, /incomplete/);
  }
  const ready = new Promise((resolve) => { started = resolve; });
  const stalled = invoke("worker.open", worker);
  await ready;
  lifetime.abort();
  await assert.rejects(stalled, /plugin is stopping/);
});

for (const compact of [true, false]) test("Workspaces checks access before Open, " + (compact ? "phone" : "desktop"), async t => {
  const app = fixture();
  const opened = [];
  const entry = { channel: id(1), name: "Studio", directory: "/home/fixture/workspaces/studio", guest: true };
  let rows = null, role = "guest";
  globalThis.paseoHost = { workspaces: {
    other: { directory: entry.directory, hostId: "elsewhere", id: "other" },
    here: { directory: entry.directory, hostId: "host", id: "here" },
  } };
  globalThis.workspaceRequestRpc = async (method, input) => {
    if (method === "channels.workspace.viewer-role") {
      assert.equal(input.channel, entry.channel);
      return { role };
    }
    assert.equal(method, "channels.workspace.discover");
    if (!rows) throw new Error("offline");
    return rows;
  };
  let screen;
  t.after(async () => {
    await act(() => screen.unmount());
    app.cleanup();
    delete globalThis.workspaceRequestRpc;
    delete globalThis.paseoHost;
  });
  await act(() => { screen = create(React.createElement(app.screens.get("team-workspaces").Component, {
    host: { id: "host" }, layout: { compact }, navigation: { openWorkspace: input => opened.push(input) },
  })); });
  const action = name => screen.root.findAllByType("SettingsAction").find(node => node.props.actionLabel === name);
  const press = name => act(() => action(name).props.onPress());
  assert.ok(!action("Skip for now"));
  rows = [];
  await press("Retry");
  await press("Skip for now");
  rows = [entry];
  await press("Check again");
  assert.match(action("Open").props.hint, /read only/);
  await press("Open");
  assert.deepEqual(opened, [{ workspaceId: "here", serverId: "host" }]);
  role = null;
  await press("Open");
  assert.ok(action("Retry"));
  assert.equal(opened.length, 1);
  await press("Retry");
  rows = [];
  await press("Open");
  assert.ok(action("Retry"));
  assert.equal(opened.length, 1);
  role = "member";
  const directory = "/home/fixture/workspaces/@" + entry.channel;
  globalThis.paseoHost.workspaces.here.directory = directory;
  rows = [{ ...entry, directory, guest: false }];
  await press("Retry");
  assert.match(action("Open").props.hint, /Workspace requests → Invited workspaces/);
  await app.publish("channels.activity", { ...activity, channels: [
    { ...quiet, path: directory, directory: "@" + entry.channel, older: [thread(42), { ...thread(44), workspaceKnown: false }, { ...thread(43), rootPreview: "[order-up-worker run=sample]" }] }, payments,
  ] });
  await press("Show threads");
  assert.deepEqual(screen.root.findAllByType("SettingsAction").filter(n => n.props.actionLabel === "Open thread")
    .map(n => n.props.label), ["Preview 42"]);
  assert.deepEqual(app.opened, [], "expanding activity never imports a session");
  const openCount = () => screen.root.findAllByType("SettingsAction").filter(node => node.props.actionLabel === "Open").length;
  assert.equal(openCount(), 1);
  await press("Open");
  assert.equal(openCount(), 1);
  await press("Open");
  assert.equal(opened.length, 3);
});

test("personal attachments keep reference links in one Markdown document on replay", async (t) => {
  const app = fixture();
  t.after(app.cleanup);
  const { transform } = app.transformers.get("assistant-files");
  const { Component } = app.renderers.get("assistant-files");
  const text = '[Source][ref]\n```paseo-file\n{"name":"a.txt","text":"ok"}\n```\n[ref]: https://example.org';
  const reply = { type: "assistant_message", text };
  const previous = globalThis.taskAgent;
  t.after(() => { globalThis.taskAgent = previous; });
  for (const [provider, newline] of [["codex", "\n"], ["claude", "\r"], ["codex", "\r\n"], ["buzz-threads", "\n"]]) {
    globalThis.taskAgent = { provider };
    const [item] = transform({ item: { ...reply, text: text.replaceAll("\n", newline) }, phase: "complete" }).items;
    let card;
    await act(() => { card = create(React.createElement(Component, { item, theme, agentId: "test" })); });
    const markdown = card.root.findByType("Markdown").props.children;
    assert.equal(markdown, provider === "buzz-threads" ? text : "[Source][ref]\n\n[ref]: https://example.org");
    await act(() => card.unmount());
  }
});

test("a Buzz selection reads past another tab's roster and checks live cwd and mapping without a render", async (t) => {
  const { createThreads } = await import("./channels/server/threads.mjs");
  const { PROVIDER } = await import("./channels/shared/threads.mjs");
  const sam = { pubkey: hex(10), name: "Sam", role: "member" };
  let rows = [sam], profiles, snapshot = activity;
  const result = data => ({ code: 0, stdout: JSON.stringify(data), stderr: "" });
  const threads = createThreads({ owner: hex(1), exec: async (_, args) => {
    if (args[2] === "channels") return result(rows);
    assert.equal(args[2], "users");
    if (profiles) {
      profiles.started.resolve();
      await profiles.release.promise;
    }
    return result([sam]);
  } });
  const agent = globalThis.taskAgent = { provider: PROVIDER, workspaceId: "ws", hostId: "host", cwd: quiet.path, metadata: {} };
  let current = agent;
  globalThis.paseoHost = { agents: { ref: () => ({ current: () => current }) } };
  const edits = [];
  globalThis.mentionComposers = () => [{
    context: "agent", prompt: "@s", agent: { provider: PROVIDER, metadata: {} },
    setPrompt: text => edits.push(text), focus() {},
  }];
  let Component, view;
  const cleanup = load(output).contributeMentions({
    addComposerItem: start,
    addComposerPillItem(item) { Component = item.Component; return () => {}; },
    composers: globalThis.mentionComposers,
    rpc(contract, input) {
      if (contract.name === "channel.role") return { role: "member" };
      assert.equal(contract.name, "channel.members");
      return threads.members(contract.input.parse(input));
    },
  }, () => activity, () => snapshot);
  t.after(async () => {
    await act(() => view?.unmount());
    cleanup();
    threads.close();
    delete globalThis.mentionComposers;
    delete globalThis.taskAgent;
    delete globalThis.paseoHost;
  });
  await act(async () => {
    view = create(React.createElement(Component, {
      theme, agentId: "one", workspaceId: "ws", host: { id: "host" }, layout: { compact: false },
    }));
  });
  const press = () => view.root.findByType("ComposerPill").props.onPress();
  await act(press);
  assert.deepEqual(edits, ["@Sam "]);
  for (const change of [
    () => { current = { ...agent, cwd: payments.path }; },
    () => { snapshot = { ...activity, channels: [{ ...payments, path: quiet.path }] }; },
    () => { current = null; },
    () => { snapshot = { ...activity, status: "stale" }; },
  ]) {
    profiles = { started: Promise.withResolvers(), release: Promise.withResolvers() };
    await act(async () => {
      const pending = press();
      await profiles.started.promise;
      change();
      profiles.release.resolve();
      await pending;
    });
    assert.equal(edits.length, 1);
    current = agent;
    snapshot = activity;
  }

  profiles = { started: Promise.withResolvers(), release: Promise.withResolvers() };
  const first = threads.members({ channel: quiet.channel });
  await profiles.started.promise;
  assert.equal(threads.members({ channel: quiet.channel }), first, "ordinary readers share work");
  rows = [];
  let pending;
  await act(async () => { pending = press(); });
  profiles.release.resolve();
  await act(async () => { await pending; });
  assert.deepEqual((await first).members, [sam]);
  assert.equal(edits.length, 1, "the second tab must not insert the departed member");
  assert.match(view.root.findByType("ComposerPill").props.label, /No matches/);
});

test("mention pills follow the posting session, recheck identity and edit only its trailing token", async (t) => {
  const { CHANNEL_KEY, PROVIDER, resolveMentions } = await import("./channels/shared/threads.mjs");
  const { THREAD_KEY } = await import("./channels/shared/handoffs.mjs");
  const person = { pubkey: hex(10), name: "Sam", role: "member" };
  const bot = { pubkey: hex(11), name: "Sam", role: "bot" };
  const alice = { pubkey: hex(12), name: "Alice", role: "member" };
  let members = [person, bot, alice], role = "member", wait;
  const edits = [], focuses = [], reads = [], pills = new Map();
  const agent = globalThis.taskAgent = {
    hostId: "host", workspaceId: "ws", provider: PROVIDER, cwd: quiet.path,
    metadata: { [CHANNEL_KEY]: payments.channel },
  };
  const composer = {
    context: "agent", agent, prompt: "hi @",
    setPrompt: text => edits.push(text), focus: options => focuses.push(options),
  };
  let agentId = "one";
  globalThis.mentionComposers = (query) => {
    assert.deepEqual(query, { agentId });
    return [composer];
  };
  const app = fixture({ pills, rpc: async (name, { channel }) => {
    if (name === "channel.role" || name === "channel.worker-mention-role") return { role };
    assert.equal(name, "channel.members");
    reads.push(channel);
    if (wait) await wait.promise;
    return { members };
  } });
  let view;
  t.after(async () => {
    await act(() => view?.unmount());
    app.cleanup();
    delete globalThis.taskAgent;
    delete globalThis.mentionComposers;
  });
  app.publish("channels.activity", activity);
  const { Component } = pills.get("buzz-mention-matches");
  const render = async (prompt, compact = false) => {
    composer.prompt = prompt;
    const element = React.createElement(Component, {
      agentId, workspaceId: "ws", host: { id: "host" }, layout: { compact }, theme,
    });
    await act(async () => { if (view) view.update(element); else view = create(element); });
  };
  const choices = () => view.root.findAllByType("ComposerPill").map(node => node.props);
  for (const text of ["hi", "mail@sam", "hi @Sam ", "@src/file", "`@Sam`"]) {
    await render(text);
    assert.deepEqual(choices(), []);
  }
  assert.deepEqual(reads, []);
  await render("first\n@");
  assert.deepEqual(reads, [payments.channel]);
  assert.equal(choices().length, 3);
  await render("first\n@AL");
  assert.deepEqual(choices().map(p => p.title), ["Channel post · Mention Alice"]);
  await act(() => choices()[0].onPress());
  assert.equal(edits[0], "first\n@Alice ");
  assert.deepEqual(resolveMentions(edits[0], members).mentions.map(m => m.pubkey), [alice.pubkey]);
  await render("first\n@s", true);
  const agentChoice = choices().find(p => p.label.endsWith(" · Agent"));
  assert.match(agentChoice.title, /0000000b.*agent/);
  await act(() => agentChoice.onPress());
  assert.match(edits[1], /^first\nnostr:npub1/);
  assert.deepEqual(resolveMentions(edits[1], members).mentions.map(m => m.pubkey), [bot.pubkey]);
  assert.deepEqual(focuses, edits.map(text => ({ selection: { start: text.length, end: text.length } })));

  members = [person];
  await act(() => choices()[0].onPress());
  assert.equal(edits.length, 2, "collision disappeared, do not silently change insertion");
  const old = choices()[0];
  wait = Promise.withResolvers();
  let pending;
  await act(async () => { pending = old.onPress(); });
  agentId = "two";
  agent.metadata = {};
  await render("@s");
  assert.deepEqual(choices().map(p => p.label), ["Loading…"]);
  assert.equal(reads.at(-1), quiet.channel);
  await act(async () => { wait.resolve(); await pending; });
  await act(() => old.onPress());
  assert.equal(edits.length, 2);
  assert.equal(choices()[0].label, "@Sam");
  await render("@sa");
  const stale = choices()[0];
  wait = Promise.withResolvers();
  await act(async () => { pending = stale.onPress(); });
  await render("@sam");
  await act(async () => { wait.resolve(); await pending; });
  await act(() => stale.onPress());
  assert.equal(edits.length, 2);
  composer.prompt = "new draft before React renders";
  await act(() => choices()[0].onPress());
  assert.equal(edits.length, 2);
  agent.cwd = "/elsewhere/workspaces/quiet";
  await render("@");
  assert.deepEqual(choices(), []);
  agent.metadata = { [CHANNEL_KEY]: quiet.channel, [THREAD_KEY]: `buzz://message?channel=${payments.channel}&id=${hex(1)}` };
  await render("@");
  assert.deepEqual(choices(), []);
  agent.metadata = { [CHANNEL_KEY]: payments.channel };
  agent.provider = "other";
  await render("@");
  assert.deepEqual(choices(), []);
  agent.provider = PROVIDER;
  role = "guest";
  await render("@");
  assert.match(choices()[0].label, /Unavailable · Retry/);
  role = "member";
  await act(() => choices()[0].onPress());
  assert.match(choices()[0].label, /@Sam/);
  agent.provider = "builder";
  agent.metadata[THREAD_KEY] = link(payments.channel, hex(42));
  members = [alice, bot, person, { ...alice, pubkey: hex(13), name: "Zoe" }];
  await render("@", true);
  assert.equal(choices().at(-1).label, "More");
  await act(() => choices().at(-1).onPress());
  assert.equal(choices()[0].label, "@Zoe");
  await act(() => choices()[0].onPress());
  assert.equal(edits.at(-1), "@Zoe ");
  assert.deepEqual(app.opened.at(-1), { rpc: "channel.worker-mention-role",
    input: { agentId, provider: "builder", root: hex(42), channel: payments.channel } });
  await render("@al", true);
  assert.equal(choices()[0].label, "@Alice");
});

test("mention pills in personal assistant chats insert references only, for the exactly mapped workspace", async (t) => {
  const { CHANNEL_KEY, PROVIDER, memberUri, resolveMentions } = await import("./channels/shared/threads.mjs");
  const { THREAD_KEY } = await import("./channels/shared/handoffs.mjs");
  const account = `wa-${"a".repeat(26)}`;
  const person = { pubkey: hex(10), name: "Sam", role: "member" };
  const alice = { pubkey: hex(12), name: "Alice", role: "member" };
  const bot = { pubkey: hex(11), name: "Scout", role: "bot" };
  let members = [person, alice, bot], role = "member", wait;
  const edits = [], focuses = [], calls = [], pills = new Map();
  const workspace = { id: "ws", hostId: "host", directory: `${payments.path}/`, background: false, archivingAt: null };
  globalThis.paseoHost = { workspaces: { ws: workspace } };
  const agent = globalThis.taskAgent = {
    hostId: "host", workspaceId: "ws", provider: "codex", cwd: payments.path, metadata: {},
  };
  // Paseo's public reads, as `usePaseo()` gives them. The composer's own agent has no `cwd` (Paseo 0.21.6).
  Object.defineProperty(globalThis.paseoHost.workspaces, "ref", { value: (id) => ({ current: () => globalThis.paseoHost.workspaces[id] ?? null }) });
  globalThis.paseoHost.agents = { ref: () => ({ current: () => globalThis.taskAgent }) };
  const composer = {
    context: "agent", prompt: "ask @", setPrompt: text => edits.push(text), focus: options => focuses.push(options),
    get agent() { return { provider: agent.provider, metadata: agent.metadata }; },
  };
  let agentId = "one";
  globalThis.mentionComposers = (query) => { assert.deepEqual(query, { agentId }); return [composer]; };
  const app = fixture({ pills, rpc: async (name, input) => {
    calls.push([name, input.channel]);
    if (name === "channel.role") return { role };
    assert.equal(name, "channel.members");
    if (wait) await wait.promise;
    return { members };
  } });
  let view;
  t.after(async () => {
    await act(() => view?.unmount());
    app.cleanup();
    delete globalThis.taskAgent;
    delete globalThis.paseoHost;
    delete globalThis.mentionComposers;
  });
  let snapshot = activity;
  app.publish("channels.activity", snapshot);
  const { Component } = pills.get("buzz-mention-matches");
  const render = async (prompt, compact = false) => {
    composer.prompt = prompt;
    const element = React.createElement(Component, { agentId, workspaceId: "ws", host: { id: "host" }, layout: { compact }, theme });
    await act(async () => { if (view) view.update(element); else view = create(element); });
  };
  const choices = () => view.root.findAllByType("ComposerPill").map(node => node.props);
  const sideEffects = () => calls.filter(([name]) => name !== "channel.role" && name !== "channel.members");

  // Both base providers and an account alias, on a desktop and a compact layout, give references only.
  for (const provider of ["codex", "claude", account]) {
    agent.provider = provider;
    agentId = `chat-${provider}`;
    for (const compact of [false, true]) {
      const before = edits.length;
      await render("ask @s", compact);
      assert.deepEqual(choices().map(p => p.label), ["@Sam", "@Scout · Agent"]);
      await act(() => choices()[0].onPress());
      assert.equal(edits.length, before + 1);
      assert.equal(edits.at(-1), `ask ${memberUri(person.pubkey)} `, `${provider} inserts a reference, not @Sam`);
      assert.ok(!edits.at(-1).includes("@"));
      assert.deepEqual(resolveMentions(edits.at(-1), members).mentions.map(m => m.pubkey), [person.pubkey]);
      assert.deepEqual(focuses.at(-1), { selection: { start: edits.at(-1).length, end: edits.at(-1).length } });
    }
  }
  assert.equal(calls.every(([, channel]) => channel === payments.channel), true);
  assert.deepEqual(sideEffects(), [], "autocomplete reads only the role and the roster");

  // Only the final token completes; plain prose, paths and code stay alone.
  for (const text of ["hi", "mail@sam", "ask @Sam ", "@src/file", "`@Sam`"]) {
    await render(text);
    assert.deepEqual(choices(), []);
  }

  // Wrong or missing mapping shows nothing.
  const none = (label) => async () => { await render("@"); assert.deepEqual(choices(), [], label); };
  agent.cwd = "/elsewhere/workspaces/payments";
  await none("cwd differs from the mapped path")();
  agent.cwd = payments.path;
  workspace.directory = "/elsewhere";
  await none("workspace directory differs")();
  workspace.directory = payments.path;
  await render("@");
  assert.equal(choices().length, 3);
  workspace.hostId = "other";
  await none("workspace on another host")();
  workspace.hostId = "host";
  workspace.archivingAt = 1;
  await none("archiving workspace")();
  workspace.archivingAt = null;
  workspace.background = true;
  await none("background workspace")();
  workspace.background = false;
  await app.publish("channels.activity", { ...activity, channels: [quiet, agents] });
  await none("no channel at the path")();
  await app.publish("channels.activity", { ...activity, channels: [payments, { ...agents, path: payments.path }] });
  await none("two channels at the path are ambiguous")();
  await app.publish("channels.activity", { ...activity, channels: [{ ...payments, canPost: false }] });
  await none("a channel the viewer cannot post to")();
  await app.publish("channels.activity", { ...activity, status: "stale" });
  await none("stale activity")();
  await app.publish("channels.activity", activity);
  agent.metadata = { [CHANNEL_KEY]: quiet.channel };
  await none("a recorded channel on a personal chat")();
  agent.metadata = { [THREAD_KEY]: `buzz://message?channel=${payments.channel}&id=${hex(1)}` };
  await none("a recorded thread on a personal chat")();
  agent.metadata = {};
  for (const provider of ["gemini", "other", "claude-code", "wa-short"]) {
    agent.provider = provider;
    await none(`provider ${provider}`)();
  }
  agent.provider = "codex";
  role = "guest";
  await render("@");
  assert.match(choices()[0].label, /Unavailable · Retry/);
  role = "member";
  agent.workspaceId = "elsewhere";
  await none("agent in another workspace")();
  agent.workspaceId = "ws";
  agent.hostId = "other";
  await none("agent on another host")();
  agent.hostId = "host";

  // A selection rechecks identity, roster, permission and draft before editing.
  agentId = "stale";
  await render("@sa");
  const base = edits.length;
  const press = choices()[0];
  members = [alice];
  await act(() => press.onPress());
  assert.equal(edits.length, base, "the member left the roster");
  members = [person, alice, bot];
  agentId = "fresh-1";
  await render("@al");
  const changedRole = choices()[0];
  role = "guest";
  await act(() => changedRole.onPress());
  assert.equal(edits.length, base, "permission was withdrawn");
  role = "member";
  agentId = "fresh-2";
  await render("@al");
  const typedMore = choices()[0];
  wait = Promise.withResolvers();
  let pending;
  await act(async () => { pending = typedMore.onPress(); });
  await render("@ali");
  await act(async () => { wait.resolve(); await pending; });
  assert.equal(edits.length, base, "the draft changed while the roster loaded");
  wait = undefined;
  agentId = "fresh-3";
  await render("@al");
  const swapped = choices()[0];
  composer.prompt = "a new draft before React renders";
  await act(() => swapped.onPress());
  assert.equal(edits.length, base, "live draft differs");
  agentId = "fresh-4";
  await render("@al");
  const reprovided = choices()[0];
  agent.provider = "claude";
  await act(() => reprovided.onPress());
  assert.equal(edits.length, base, "the provider changed since the pill rendered");
  agent.provider = "codex";
  agentId = "fresh-5";
  await render("@al");
  const moved = choices()[0];
  agent.cwd = "/elsewhere/workspaces/payments";
  await act(() => moved.onPress());
  assert.equal(edits.length, base, "the working directory changed since the pill rendered");
  agent.cwd = payments.path;

  // A workspace or mapping that moves while the press awaits, with no cwd on the composer's agent, edits nothing.
  agentId = "fresh-6";
  await render("@al");
  const movedWorkspace = choices()[0];
  wait = Promise.withResolvers();
  let inFlight;
  await act(async () => { inFlight = movedWorkspace.onPress(); });
  workspace.directory = "/elsewhere";
  await act(async () => { wait.resolve(); await inFlight; });
  assert.equal(edits.length, base, "the workspace moved before React committed");
  wait = undefined;
  workspace.directory = payments.path;
  agentId = "fresh-7";
  await render("@al");
  const remapped = choices()[0];
  wait = Promise.withResolvers();
  await act(async () => { inFlight = remapped.onPress(); });
  await app.publish("channels.activity", { ...activity, channels: [{ ...payments, channel: quiet.channel }] });
  await act(async () => { wait.resolve(); await inFlight; });
  assert.equal(edits.length, base, "the path now maps to another channel");
  wait = undefined;
  await app.publish("channels.activity", activity);
  agentId = "fresh-8";
  await render("@al");
  const hostMoved = choices()[0];
  workspace.hostId = "other";
  await act(() => hostMoved.onPress());
  assert.equal(edits.length, base, "the workspace is on another host");
  workspace.hostId = "host";

  // A press never accepts a permission or roster confirmed before it: a background read in flight is waited for, then repeated.
  // Hold the roster's 30 s refresh timers, so the test fires one by hand.
  const realSetTimeout = globalThis.setTimeout, held = [];
  globalThis.setTimeout = (fn, ms, ...rest) => ms === 30_000 ? (held.push(fn), { unref() {} }) : realSetTimeout(fn, ms, ...rest);
  agentId = "fresh-9";
  await render("@al");
  const early = choices()[0];
  wait = Promise.withResolvers();
  await act(async () => { held.splice(0).forEach((fn) => fn()); });
  await act(async () => { inFlight = early.onPress(); });
  role = "guest";
  await act(async () => { wait.resolve(); await inFlight; });
  assert.equal(edits.length, base, "the viewer became a guest while a background roster read ran");
  role = "member";
  wait = undefined;
  globalThis.setTimeout = realSetTimeout;

  // A press queued in one tab never edits another tab's composer.
  agentId = "cross-1";
  await render("@al");
  wait = Promise.withResolvers();
  const crossTab = choices()[0];
  await act(async () => { pending = crossTab.onPress(); });
  agentId = "other-tab";
  composer.prompt = "@al";
  await render("@al");
  await act(async () => { wait.resolve(); await pending; });
  await act(() => crossTab.onPress());
  assert.equal(edits.length, base, "stale press from the previous tab");
  wait = undefined;
  assert.deepEqual(sideEffects(), [], "no step posted, sent, woke or notified");
});

test("the plugin does not offer personal chat suggestions where Buzz thread sessions already own them", async (t) => {
  const { PROVIDER } = await import("./channels/shared/threads.mjs");
  const pills = new Map();
  globalThis.paseoHost = { workspaces: { ws: { id: "ws", hostId: "host", directory: quiet.path } } };
  const agent = globalThis.taskAgent = { hostId: "host", workspaceId: "ws", provider: PROVIDER, cwd: quiet.path, metadata: {} };
  const composer = { context: "agent", agent, prompt: "@", setPrompt() { throw new Error("no edit"); }, focus() {} };
  globalThis.mentionComposers = () => [composer];
  const app = fixture({ pills, rpc: async (name) => name === "channel.role" ? { role: "member" } : { members: [{ pubkey: hex(12), name: "Alice", role: "member" }] } });
  let view;
  t.after(async () => { await act(() => view?.unmount()); app.cleanup(); delete globalThis.taskAgent; delete globalThis.paseoHost; delete globalThis.mentionComposers; });
  app.publish("channels.activity", activity);
  await act(async () => { view = create(React.createElement(pills.get("buzz-mention-matches").Component,
    { agentId: "a", workspaceId: "ws", host: { id: "host" }, layout: { compact: false }, theme })); });
  // A thread session keeps its `@Name` text: only private chats are reference-only.
  assert.equal(view.root.findAllByType("ComposerPill").length, 1);
});

test("a draft needs its own channel before first send and rechecks selection", async t => {
  const { CHANNEL_KEY, PROVIDER } = await import("./channels/shared/threads.mjs");
  const items = new Map(), edits = [];
  const draft = globalThis.draftComposer = {
    context: "draft", agent: { provider: PROVIDER, metadata: {} }, prompt: "sample @",
    setPrompt: value => edits.push(value), focus() {},
  };
  let role = "member";
  const app = fixture({ items, pills: new Map(), rpc: async (name, input) => {
    assert.equal(input.channel, payments.channel);
    return name === "channel.role" ? { role } : { members: [{ pubkey: hex(8), name: "Amy", role: "member" }] };
  } });
  let view;
  const render = () => act(async () => {
    const element = React.createElement(items.get("buzz-mention").Component, { theme });
    if (view) view.update(element); else view = create(element);
  });
  t.after(async () => {
    await act(() => view.unmount());
    delete globalThis.draftComposer;
    app.cleanup();
  });
  await app.publish("channels.activity", activity);
  await render();
  assert.deepEqual(app.opened, [], "never guess from focus");
  draft.agent.metadata[CHANNEL_KEY] = payments.channel;
  await render();
  const choose = () => act(async () => {
    view.root.findByProps({ accessibilityLabel: "Mention Amy" }).props.onPress();
    await new Promise(resolve => setImmediate(resolve));
  });
  await choose();
  assert.deepEqual(edits, ["sample @Amy "]);
  role = "guest";
  await choose();
  assert.equal(edits.length, 1);
});

test("bound preview uses timeline identity and retains the question on failure", async t => {
  const app = fixture({ rpc: async (name, input) => {
    assert.equal(name, "inbox.preview");
    assert.deepEqual(input, { agentId: id(1), run_id: id(2), item_id: "layout", revision: 3, attempt: 1 });
    return { kind: "pair", content: ["one", "two"], expires: Date.now() + 5000,
      author: id(3), caption: "Width", question: "Which?", answered: false };
  } });
  t.after(app.cleanup);
  const { transform } = app.transformers.get("buzz-run-preview");
  const [item] = transform({ phase: "complete", item: { type: "assistant_message",
    text: "Export still failing\nWidth\nWhich?\n[preview " + id(2) + " 1 layout 3]" } }).items;
  const { Component } = app.renderers.get(item.kind);
  let card;
  await act(() => { card = create(React.createElement(Component, { item, theme, agentId: id(1) })); });
  const images = card.root.findAllByType("Image");
  assert.deepEqual(images.map(image => image.props.source.uri), ["one", "two"]);
  assert.ok(JSON.stringify(card.toJSON()).includes(id(3)));
  assert.match(JSON.stringify(card.toJSON()), /Export still failing.*Width.*Which\?/);
  await act(() => images[0].props.onError());
  assert.match(JSON.stringify(card.toJSON()), /Export still failing.*Which\?.*Preview unavailable/);
  await act(() => card.unmount());
});

test("an assistant chat shows Private, explains sharing, and switches both ways", async (t) => {
  const pills = new Map(), calls = [];
  let state = { available: true, workspace: "engineering", shared: false, channel: null, root: null, waiting: 0, others: 0, held: false, people: ["Alex", "Sam"] };
  const app = fixture({ pills, rpc: async (name, input) => {
    if (name === "chat.share") { calls.push(input.shared); state = { ...state, shared: input.shared, channel: id(1), root: input.shared ? hex(1) : null }; }
    return state;
  } });
  t.after(app.cleanup);
  let Popover, pill, popover;
  const { Component } = pills.get("buzz-share-chat");
  await act(async () => { pill = create(React.createElement(Component, { agentId: "chat", theme, openPopover: (Content) => { Popover = Content; } })); });
  t.after(() => act(() => pill.unmount()));
  const shown = () => pill.root.findByType("ComposerPill").props;
  assert.equal(shown().label, "Private");
  act(() => shown().onPress());
  await act(async () => { popover = create(React.createElement(Popover, { agentId: "chat", theme, close() {} })); });
  t.after(() => act(() => popover.unmount()));
  assert.match(textOf(popover.root), /Only you can see this chat.*Alex and Sam can answer and correct.*Earlier messages and tool activity stay private/);
  const press = (label) => act(async () => popover.root.findByProps({ accessibilityLabel: label }).props.onPress());
  await press("Share with engineering");
  assert.equal(shown().label, "Shared with engineering");
  await press("Open thread");
  assert.ok(app.opened.some((entry) => entry.screen?.screenId === "inbox"));
  await press("Make private");
  assert.equal(shown().label, "Private");
  assert.deepEqual(calls, [true, false]);
});

/** The New workspace screen: the plugin's two items over one composer and setup. */
async function newWorkspace(t) {
  const items = new Map(), asked = [];
  const offers = { "home:claude": "engineering", "docs:claude": "docs" };
  const app = fixture({ items, rpc: async (name, { projectId, provider }) => {
    assert.equal(name, "chat.share-offer");
    asked.push([projectId, provider]);
    const workspace = offers[`${projectId}:${provider}`] ?? null;
    return { available: workspace !== null, workspace, channel: workspace && id(workspace === "docs" ? 2 : 1), people: ["Alex"] };
  } });
  t.after(app.cleanup);
  const screen = { projectId: "home", provider: "claude", isolation: "local", context: "new-workspace", compact: false, metadata: {}, workspaceMetadata: {} };
  const Visit = app.newWorkspaceItems.get("buzz-share-new-chat").Component;
  const Choice = items.get("buzz-share-new-chat").Component;
  const patch = (target, change) => { for (const [key, value] of Object.entries(change)) { if (value === null) delete target[key]; else target[key] = value; } };
  let tree;
  const render = () => {
    globalThis.newWorkspaceSetup = { project: { id: screen.projectId, name: screen.projectId }, isolation: screen.isolation, metadata: { ...screen.workspaceMetadata },
      setMetadata: async (change) => { patch(screen.workspaceMetadata, change); } };
    globalThis.draftComposer = { context: screen.context, agent: { provider: screen.provider, metadata: { ...screen.metadata } },
      setMetadata: async (change) => { patch(screen.metadata, change); } };
    return React.createElement(React.Fragment, null, React.createElement(Visit, { theme, layout: { compact: screen.compact } }), React.createElement(Choice, { theme }));
  };
  // The host renders again after each change; a few turns let effects and reads settle.
  const settle = async () => { for (let i = 0; i < 4; i++) await act(async () => { tree.update(render()); await new Promise((resolve) => setImmediate(resolve)); }); };
  const open = async () => { await act(async () => { tree = create(render()); }); await settle(); };
  await open();
  t.after(() => act(() => tree.unmount()));
  const change = async (next) => { Object.assign(screen, next); await settle(); };
  const pill = () => tree.root.findAllByType("ComposerPill")[0]?.props.label ?? null;
  const share = async () => {
    await act(async () => tree.root.findByType("ComposerPill").props.onPress());
    await act(async () => tree.root.findAll((node) => node.type === "Pressable" && node.props.accessibilityLabel.startsWith("Shared with"))[0].props.onPress());
    await settle();
  };
  return { screen, asked, change, pill, share, tree: () => tree, revisit: async () => { await act(() => tree.unmount()); await open(); } };
}

test("the New workspace screen starts private and offers Shared with its audience", async (t) => {
  const w = await newWorkspace(t);
  assert.equal(w.pill(), "Private");
  assert.equal(w.screen.metadata["buzz-chat-share"], undefined, "private sends no choice");
  await act(async () => w.tree().root.findByType("ComposerPill").props.onPress());
  assert.match(textOf(w.tree().root), /Private: only you can see this chat.*Everyone in the engineering channel can read this chat.*Alex can answer and correct your assistant.*Tool activity and reasoning stay private/);
  await w.share();
  assert.equal(w.pill(), "Shared with engineering");
  assert.equal(w.tree().root.findAllByProps({ testID: "buzz-share-new-audience" }).length, 0, "the dialog showed it on a wide screen");
  await w.change({ compact: true });
  assert.match(textOf(w.tree().root), /Shared with engineering\. Everyone in the engineering channel can read this chat.*for the provider you made it with: with another one, your message is not sent\./);
  const choice = w.screen.metadata["buzz-chat-share"];
  assert.deepEqual([choice.channel, choice.provider, choice.visit], [id(1), "claude", w.screen.workspaceMetadata["buzz-chat-share-visit"]]);
});

test("changing the workspace or provider resets the choice to private", async (t) => {
  const w = await newWorkspace(t);
  for (const [away, back, label] of [
    [{ projectId: "docs" }, { projectId: "home" }, "Private"],
    [{ provider: "codex" }, { provider: "claude" }, null],
    [{ isolation: "worktree" }, { isolation: "local" }, null],
  ]) {
    await w.share();
    await w.change(away);
    assert.equal(w.pill(), label);
    assert.equal(w.screen.metadata["buzz-chat-share"], undefined);
    await w.change(back);
    assert.equal(w.pill(), "Private");
  }
});

test("an earlier Shared choice is not remembered on the next visit", async (t) => {
  const w = await newWorkspace(t);
  await w.share();
  const before = w.screen.workspaceMetadata["buzz-chat-share-visit"];
  await w.revisit();
  assert.notEqual(w.screen.workspaceMetadata["buzz-chat-share-visit"], before);
  assert.equal(w.pill(), "Private");
  assert.equal(w.screen.metadata["buzz-chat-share"], undefined);
});

test("a project or provider that cannot be shared offers nothing", async (t) => {
  const w = await newWorkspace(t);
  await w.change({ projectId: "scratch" });
  assert.equal(w.pill(), null);
  await w.change({ projectId: "home", isolation: "worktree" });
  assert.equal(w.pill(), null);
});

test("a retry in the workspace keeps the choice and can make it private", async (t) => {
  const w = await newWorkspace(t);
  await w.share();
  await w.change({ context: "draft" });
  assert.equal(w.pill(), "Shared with engineering", "the choice travels with the kept draft");
  await w.change({ provider: "codex" });
  assert.equal(w.pill(), "Private", "another provider resets the kept draft too, and says so");
  assert.equal(w.screen.metadata["buzz-chat-share"], undefined);
  await w.change({ context: "new-workspace", provider: "claude" });
  await w.share();
  await w.change({ context: "draft" });
  await act(async () => w.tree().root.findByType("ComposerPill").props.onPress());
  await act(async () => w.tree().root.findByProps({ accessibilityLabel: "Private" }).props.onPress());
  await w.change({});
  assert.equal(w.pill(), "Private");
  assert.equal(w.screen.metadata["buzz-chat-share"], undefined);
});

test("a kept draft that lost its choice says it is Private before sending", async (t) => {
  const w = await newWorkspace(t);
  await w.share();
  // A reload keeps the draft's text and loses its metadata.
  delete w.screen.metadata["buzz-chat-share"];
  await w.change({ context: "draft" });
  await w.revisit();
  assert.equal(w.pill(), "Private");
  await act(async () => w.tree().root.findByType("ComposerPill").props.onPress());
  assert.match(textOf(w.tree().root), /This draft will be sent as a private chat/);
  assert.equal(w.tree().root.findAllByType("Pressable").length, 0, "a draft cannot be switched to Shared");
  await w.change({ provider: "buzz-threads" });
  assert.equal(w.pill(), null, "only assistant chats can be shared at all");
});

test("a chat with no channel to share with shows no pill", async (t) => {
  const pills = new Map();
  const app = fixture({ pills, rpc: async () => ({ available: false, workspace: null, shared: false, channel: null, root: null, waiting: 0, others: 0, held: false, people: [] }) });
  t.after(app.cleanup);
  let pill;
  await act(async () => { pill = create(React.createElement(pills.get("buzz-share-chat").Component, { agentId: "worker", theme, openPopover() {} })); });
  t.after(() => act(() => pill.unmount()));
  assert.equal(pill.toJSON(), null);
});

test("production registerClient + sharedReads wires live buzz-threads sessions (ignoring closed) into CatchupBoardScreen", async (t) => {
  const { registerClient, sharedReads } = load(output);
  const screens = new Map();
  const sidebar = new Map();
  const subscriptions = new Map();
  const viewerKey = hex(0xaa);
  const chId = id(1);
  const rootId = hex(1);
  const runId = "dddd4444-4444-4444-8444-444444444444";
  const handoffId = hex(0xd4);
  const nowSecs = Math.floor(Date.now() / 1000);
  const fetchCalls = [];
  const readStream = sharedReads(async (input) => {
    fetchCalls.push(input);
    return {
      ...input,
      viewer: viewerKey,
      epoch: "ep-prod",
      bindings: [{ childId: "child-prod", handoffId, runId, revision: 1, attempt: 1, decisionId: "dec-prod" }],
      snapshots: [
        {
          version: 1,
          handoffId,
          channel: chId,
          root: rootId,
          runId,
          revision: 1,
          state: "waiting",
          goal: "Prod wiring check",
          step: "Needs approval",
          updatedAt: new Date((nowSecs - 10) * 1000).toISOString(),
          blocker: null,
          outcome: null,
          allowedActions: ["status"],
          runLink: null,
          decision: { id: "dec-prod", assignee: viewerKey, question: "Ship production build?" },
        },
      ],
    };
  });
  const priorHost = globalThis.paseoHost;
  globalThis.paseoHost = {
    agents: [
      // Closed session on the same route MUST NOT suppress the live session as ambiguous!
      {
        id: "parent-closed",
        hostId: "host",
        provider: "buzz-threads",
        status: "closed",
        metadata: { "buzz-channels.channel": chId, "buzz-channels.thread": `buzz://message?channel=${chId}&id=${rootId}` },
      },
      {
        id: "parent-live",
        hostId: "host",
        provider: "buzz-threads",
        status: "idle",
        metadata: { "buzz-channels.channel": chId, "buzz-channels.thread": `buzz://message?channel=${chId}&id=${rootId}` },
      },
    ],
  };
  const register = (map) => (entry) => { map.set(entry.id, entry); return () => map.delete(entry.id); };
  const cleanup = registerClient(
    {
      addScreen: register(screens),
      addTimelineTransformer: () => () => {},
      addTimelineRenderer: () => () => {},
      addSidebarHeaderItem: register(sidebar),
      addWorkspaceRowBadgeItem: () => () => {},
      addSidebarView: () => () => {},
      addNewWorkspaceItem: () => () => {},
      addWorkspacePanel: () => () => {},
      addComposerItem: () => () => {},
      addComposerPill: () => () => {},
      addChatFooterItem: () => () => {},
      subscribe(contract, _input, onEvent) {
        subscriptions.set(contract.name, onEvent);
        return () => subscriptions.delete(contract.name);
      },
      rpc(contract) {
        if (contract.name === "channels.catchup.state") {
          return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: Date.now(), orderUp: null });
        }
        return Promise.resolve({});
      },
    },
    readStream,
  );
  t.after(() => {
    cleanup();
    globalThis.paseoHost = priorHost;
  });
  await act(async () => {
    subscriptions.get("channels.activity")({
      status: "live",
      marker: { epoch: "ep-prod", sequence: 1 },
      refreshedAt: Date.now(),
      error: null,
      viewer: viewerKey,
      channels: [
        {
          directory: "ops",
          path: "/w/ops",
          channel: chId,
          name: "ops",
          people: ["You"],
          canPost: true,
          threads: [
            {
              root: rootId,
              messages: 1,
              people: ["You"],
              starter: { pubkey: viewerKey, name: "You" },
              participants: [{ pubkey: viewerKey, name: "You" }],
              openable: true,
              lastAt: nowSecs - 30,
              lastAuthor: viewerKey,
              lastPreview: "Release check",
              rootPreview: "Production release",
              agents: [],
            },
          ],
        },
      ],
    });
    subscriptions.get("inbox.items")({ status: "live", error: null, supported: true, items: [] });
  });
  let view;
  const Screen = screens.get("buzz-board").Component;
  await act(async () => {
    view = create(React.createElement(Screen, {
      theme: { colors: { surface0: "#fff", surface1: "#fff", surface2: "#eee", border: "#ddd", foreground: "#111", foregroundMuted: "#555", accent: "#06f", accentForeground: "#fff", statusDanger: "#d00", statusWarning: "#b70", statusSuccess: "#080" } },
      host: { id: "host", label: "host" },
      layout: { compact: false, platform: "web" },
      params: {},
    }));
  });
  t.after(() => act(() => view.unmount()));
  await act(async () => { await Promise.resolve(); await Promise.resolve(); });
  assert.equal(fetchCalls.length, 1);
  assert.equal(fetchCalls[0].parentId, "parent-live");
  assert.match(textOf(view.root), /Ship production build\?/);
});

test("production sharedReads: overlapping refresh ambiguity is blocked and stale route-B auth never poisons route-A open", async (t) => {
  const { registerClient, sharedReads } = load(output);
  const screens = new Map();
  const sidebar = new Map();
  const subscriptions = new Map();
  const viewerKey = hex(0xbb);
  const chId = id(2);
  const rootA = hex(0x21);
  const rootB = hex(0x22);
  const runA = "aaaa1111-1111-4111-8111-111111111111";
  const runB = "bbbb2222-2222-4222-8222-222222222222";
  const handoffA = hex(0xa1);
  const handoffB = hex(0xb2);
  const nowSecs = Math.floor(Date.now() / 1000);
  const updatedIso = new Date((nowSecs - 10) * 1000).toISOString();

  const makeRead = (input, pairs) => ({
    ...input,
    viewer: viewerKey,
    epoch: "ep-two-route",
    bindings: pairs.map((p) => ({
      childId: p.childId,
      handoffId: p.handoffId,
      runId: p.runId,
      revision: 1,
      attempt: 1,
      decisionId: p.decisionId,
      openOrigin: "https://order-up.example",
    })),
    snapshots: pairs.map((p) => ({
      version: 1,
      handoffId: p.handoffId,
      channel: input.channel,
      root: input.root,
      runId: p.runId,
      revision: 1,
      state: "waiting",
      goal: p.goal,
      step: "Waiting on owner",
      updatedAt: updatedIso,
      blocker: null,
      outcome: null,
      allowedActions: ["status", "open"],
      runLink: `https://order-up.example/runs/${p.runId}`,
      decision: { id: p.decisionId, assignee: viewerKey, question: p.question },
    })),
  });

  const pairA = { childId: "child-a", handoffId: handoffA, runId: runA, decisionId: "dec-a", goal: "Goal A", question: "Approve Route A?" };
  const pairB = { childId: "child-b", handoffId: handoffB, runId: runB, decisionId: "dec-b", goal: "Goal B", question: "Approve Route B?" };

  let resolveBAuth = null;
  let deferNextB = false;
  const readStream = sharedReads(async (input) => {
    if (input.root === rootA) return makeRead(input, [pairA]);
    if (input.root === rootB && deferNextB) {
      deferNextB = false;
      return new Promise((resolve) => { resolveBAuth = (pairs) => resolve(makeRead(input, pairs)); });
    }
    return makeRead(input, [pairB]);
  });

  const openedUrls = [];
  const priorOpen = globalThis.onOpenExternalUrl;
  const priorHost = globalThis.paseoHost;
  globalThis.onOpenExternalUrl = (url) => {
    openedUrls.push(url);
    return Promise.resolve();
  };
  globalThis.paseoHost = {
    agents: [
      {
        id: "parent-a",
        hostId: "host",
        provider: "buzz-threads",
        status: "idle",
        metadata: { "buzz-channels.channel": chId, "buzz-channels.thread": `buzz://message?channel=${chId}&id=${rootA}` },
      },
      {
        id: "parent-b",
        hostId: "host",
        provider: "buzz-threads",
        status: "idle",
        metadata: { "buzz-channels.channel": chId, "buzz-channels.thread": `buzz://message?channel=${chId}&id=${rootB}` },
      },
    ],
  };

  const register = (map) => (entry) => { map.set(entry.id, entry); return () => map.delete(entry.id); };
  const cleanup = registerClient(
    {
      addScreen: register(screens),
      addTimelineTransformer: () => () => {},
      addTimelineRenderer: () => () => {},
      addSidebarHeaderItem: register(sidebar),
      addWorkspaceRowBadgeItem: () => () => {},
      addSidebarView: () => () => {},
      addNewWorkspaceItem: () => () => {},
      addWorkspacePanel: () => () => {},
      addComposerItem: () => () => {},
      addComposerPill: () => () => {},
      addChatFooterItem: () => () => {},
      subscribe(contract, _input, onEvent) {
        subscriptions.set(contract.name, onEvent);
        return () => subscriptions.delete(contract.name);
      },
      rpc(contract) {
        if (contract.name === "channels.catchup.state") {
          return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: Date.now(), orderUp: null });
        }
        return Promise.resolve({});
      },
    },
    readStream,
  );
  t.after(() => {
    cleanup();
    globalThis.onOpenExternalUrl = priorOpen;
    globalThis.paseoHost = priorHost;
  });

  let seq = 1;
  const publishActivity = () =>
    subscriptions.get("channels.activity")({
      status: "live",
      marker: { epoch: "ep-two-route", sequence: seq++ },
      refreshedAt: Date.now(),
      error: null,
      viewer: viewerKey,
      channels: [
        {
          directory: "ops",
          path: "/w/ops",
          channel: chId,
          name: "ops",
          people: ["You"],
          canPost: true,
          threads: [
            {
              root: rootA,
              messages: 1,
              people: ["You"],
              starter: { pubkey: viewerKey, name: "You" },
              participants: [{ pubkey: viewerKey, name: "You" }],
              openable: true,
              lastAt: nowSecs - 30,
              lastAuthor: viewerKey,
              lastPreview: "Thread A",
              rootPreview: "Route A thread",
              agents: [],
            },
            {
              root: rootB,
              messages: 1,
              people: ["You"],
              starter: { pubkey: viewerKey, name: "You" },
              participants: [{ pubkey: viewerKey, name: "You" }],
              openable: true,
              lastAt: nowSecs - 25,
              lastAuthor: viewerKey,
              lastPreview: "Thread B",
              rootPreview: "Route B thread",
              agents: [],
            },
          ],
        },
      ],
    });

  await act(async () => {
    publishActivity();
    subscriptions.get("inbox.items")({ status: "live", error: null, supported: true, items: [] });
  });
  let view;
  const Screen = screens.get("buzz-board").Component;
  await act(async () => {
    view = create(React.createElement(Screen, {
      theme: { colors: { surface0: "#fff", surface1: "#fff", surface2: "#eee", border: "#ddd", foreground: "#111", foregroundMuted: "#555", accent: "#06f", accentForeground: "#fff", statusDanger: "#d00", statusWarning: "#b70", statusSuccess: "#080" } },
      host: { id: "host", label: "host" },
      layout: { compact: false, platform: "web" },
      params: {},
    }));
  });
  t.after(() => act(() => view.unmount()));
  await act(async () => { await Promise.resolve(); await Promise.resolve(); });

  // 1. Start opening Route B with deferred auth; overlapping activity refresh publishes B alone (changing serial);
  //    then Route B auth returns ambiguous B + A -> MUST be blocked (no external URL opened)!
  deferNextB = true;
  const openBtnB = view.root
    .findAllByType("Pressable")
    .find((p) => p.props.accessibilityLabel === "Open linked run for Route B thread");
  assert.ok(openBtnB, "Open run button rendered for Route B");
  await act(async () => { openBtnB.props.onPress(); });
  assert.ok(resolveBAuth, "Route B authorization reread started");
  await act(async () => {
    publishActivity();
    await Promise.resolve();
    await Promise.resolve();
  });
  await act(async () => {
    resolveBAuth([pairB, pairA]);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
  });
  assert.deepEqual(openedUrls, [], "overlapping refresh must not bypass ambiguous authorization reread on Route B");

  // 2. Activity refresh restores clean B alone; opening Route A MUST succeed (Route B's stale auth
  //    containing A must NEVER poison Route A's unrelated open!).
  await act(async () => {
    publishActivity();
    await Promise.resolve();
    await Promise.resolve();
  });
  const openBtnA = view.root
    .findAllByType("Pressable")
    .find((p) => p.props.accessibilityLabel === "Open linked run for Route A thread");
  assert.ok(openBtnA, "Open run button rendered for Route A");
  await act(async () => {
    openBtnA.props.onPress();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
  });
  assert.deepEqual(
    openedUrls,
    [`https://order-up.example/runs/${runA}`],
    "Route B stale cached auth containing runA must not poison opening Route A",
  );
});

test("inactive linkedRunSource keeps New result markers visible and fires zero linkedRuns RPCs", async (t) => {
  const viewer = hex(71);
  const chId = id(71);
  const threadRoot = hex(72);
  const nowSec = Math.floor(Date.now() / 1000);
  const prevHost = globalThis.paseoHost;
  globalThis.paseoHost = {
    agents: [
      {
        id: "parent-inactive-feed",
        hostId: "host",
        status: "idle",
        title: "Completed thread without PR",
        cwd: `/home/fixture/workspaces/eng`,
        metadata: {
          "buzz.channel": chId,
          "buzz.thread": `buzz://message?channel=${chId}&id=${threadRoot}`,
        },
      },
    ],
    workspaces: {},
  };
  t.after(() => { globalThis.paseoHost = prevHost; });

  let linkedRpcCalls = 0;
  const f = fixture({
    rpc: async (name) => {
      if (name === "channels.catchup.state") {
        return { checked: {}, watermarks: {}, updatedAt: nowSec * 1000, orderUp: null };
      }
      if (name === "thread.linked-runs") {
        linkedRpcCalls += 1;
      }
      throw new Error(`Unexpected RPC ${name}`);
    },
  });
  t.after(f.cleanup);

  await act(async () => {
    f.publish("channels.activity", {
      status: "live",
      error: null,
      viewer,
      linkedRunSource: false,
      refreshedAt: nowSec * 1000,
      marker: { epoch: "epoch-inactive", sequence: 1 },
      channels: [
        {
          channel: chId,
          name: "eng",
          directory: "eng",
          path: "/home/fixture/workspaces/eng",
          canPost: true,
          people: ["Taylor"],
          threads: [
            {
              root: threadRoot,
              messages: 2,
              people: ["Taylor", "Ada"],
              starter: { pubkey: viewer, name: "Taylor" },
              participants: [{ pubkey: viewer, name: "Taylor" }],
              openable: true,
              lastAt: nowSec - 60,
              lastAuthor: hex(73),
              lastPreview: "Finished the benchmark summary.",
              rootPreview: "Run the benchmark summary",
              agents: [
                {
                  pubkey: hex(73),
                  name: "Ada",
                  owner: { pubkey: viewer, name: "Taylor" },
                  state: "stopped",
                  reason: "done",
                  source: "summary",
                  text: "Finished the benchmark summary.",
                  at: nowSec - 60,
                },
              ],
              agentFacts: {
                complete: true,
                allStopped: true,
                viewerOwnsAgent: true,
                latest: {
                  pubkey: hex(73),
                  name: "Ada",
                  owner: { pubkey: viewer, name: "Taylor" },
                  state: "stopped",
                  reason: "done",
                  source: "summary",
                  text: "Finished the benchmark summary.",
                  at: nowSec - 60,
                },
                viewerBlocked: null,
                active: null,
              },
            },
          ],
          older: [],
        },
      ],
    });
    f.publish("inbox.items", { status: "live", error: null, supported: true, items: [] });
  });

  const Screen = f.screens.get("buzz-board").Component;
  let view;
  await act(async () => {
    view = create(React.createElement(Screen, {
      theme: { colors: { surface0: "#fff", surface1: "#fff", surface2: "#eee", border: "#ddd", foreground: "#111", foregroundMuted: "#555", accent: "#06f", accentForeground: "#fff", statusDanger: "#d00", statusWarning: "#b70", statusSuccess: "#080" } },
      host: { id: "host", label: "host" },
      layout: { compact: false, platform: "web" },
      params: {},
    }));
  });
  t.after(() => act(() => view.unmount()));
  await act(async () => {
    for (let i = 0; i < 6; i += 1) await Promise.resolve();
  });

  const texts = view.root.findAllByType("Text").map((node) => node.children.join(""));
  assert.equal(linkedRpcCalls, 0, "inactive linkedRunSource must not issue linkedRuns RPCs");
  assert.ok(
    texts.some((text) => text.includes("New result")),
    `expected New result badge when linkedRunSource is false, got: ${JSON.stringify(texts)}`,
  );
});
