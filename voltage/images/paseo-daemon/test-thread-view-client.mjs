// The thread view's renderers and roster strip in a stock Paseo client
// (Decision 9 of voltage/paseo-public-workspaces.md). CI runs this file with
// each supported app version's packages under PASEO_TEST_PREFIX.
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { personColor } from "./channels/shared/colors.mjs";
import { KINDS, itemUpdates, parseItem } from "./channels/shared/thread-view.mjs";
import { THREADS_LABEL, registerThreadsProvider } from "./channels/server/provider.mjs";

const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Install the stock Paseo test dependencies under PASEO_TEST_PREFIX");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");

const dir = await mkdtemp(join(tmpdir(), "buzz-thread-view-"));
after(() => rm(dir, { recursive: true, force: true }));
const output = join(dir, "thread-view.cjs");
const host = {
  "react-native": 'export const Image = "Image", ScrollView = "ScrollView", Linking = {}, Platform = {select:()=>({})}, Pressable = "Pressable", Text = "Text", TextInput = "TextInput", View = "View";'
    + "export const StyleSheet = { create: (styles) => styles };",
  "@getpaseo/plugin/client": "export const useAgents = null, useWorkspace = null, useWorkspaces = null, useComposer = null, useNewWorkspace = null, useRpc = null; export const usePaseo = () => globalThis.goalPaseo, openExternalUrl = async (url) => globalThis.openedRuns.push(url), useAgent = (agentId, select) => select(globalThis.threadViewAgents[agentId]);"
    + "export const useComposers = (selector) => globalThis.threadViewComposers?.[selector.agentId] ?? [];",
  "@getpaseo/plugin/client/ui": 'export const Action = null, Combobox = null, FlatList = null, Modal = {}, SettingsAction = null, SettingsCard = null, SettingsInput = null, SettingsRow = null, SettingsSelect = null, SettingsSwitch = null, SidebarRow = null, TextInput = null, WorkspaceRowBadge = null, useToast = null; export const Icon = "Icon", Markdown = "Markdown", ComposerPill = "ComposerPill", ScrollView = "ScrollView";',
};
await build({
  // The thread view, and the mention focus the inbox records before it opens a thread.
  stdin: {
    contents: 'export * as contracts from "../shared/contracts"; export { default as contribute, registerClient, sharedReads, openNotification } from "../index.client.tsx"; export * from "./thread-view.tsx"; export * from "./linked-goals.tsx"; export * from "./handoffs.tsx"; export { focusQuestion, focusDecision } from "./open-thread.ts";',
    resolveDir: fileURLToPath(new URL("./channels/client/", import.meta.url)), loader: "ts",
  },
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")],
  plugins: [{ name: "paseo-host", setup(builder) {
    builder.onResolve({ filter: /^react(\/jsx-runtime)?$/ }, ({ path }) => ({ path: load.resolve(path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(\/ui)?)$/ }, ({ path }) => ({ path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: host[path] }));
  } }],
});
const { contributeThreadView } = load(output);
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
after(() => { delete globalThis.IS_REACT_ACT_ENVIRONMENT; });

const hex = (n) => n.toString(16).padStart(64, "0");
const channel = "11111111-1111-4111-8111-111111111111";
const otherChannel = "22222222-2222-4222-8222-222222222222";
const root = hex(1);
const owner = hex(0xa), sam = hex(0xb), avery = hex(0xc);
const link = (c, r) => `buzz://message?channel=${c}&id=${r}`;
globalThis.threadViewAgents = {
  session: { provider: "buzz-threads", metadata: { "buzz-channels.channel": channel, "buzz-channels.thread": link(channel, root) } },
  elsewhere: { provider: "buzz-threads", metadata: { "buzz-channels.channel": otherChannel, "buzz-channels.thread": link(otherChannel, hex(2)) } },
  unrecorded: { provider: "buzz-threads", metadata: {} },
  native: { provider: "claude", metadata: { "buzz-channels.channel": channel, "buzz-channels.thread": link(channel, root) } },
};
const light = { foreground: "#18181b", foregroundMuted: "#52525b", border: "#e4e4e7", surface2: "#f4f4f5", statusWarning: "#b45309" };
const dark = { foreground: "#fafafa", foregroundMuted: "#a1a1aa", border: "#3f3f46", surface2: "#27272a", statusWarning: "#f59e0b" };

function contributed({ footer = true, pill = false, rpc = async () => ({ accepted: true }) } = {}) {
  const renderers = new Map(), footers = new Map(), pills = new Map();
  const client = {
    ...(pill ? { addComposerPillItem(entry) { pills.set(entry.id, entry); return () => pills.delete(entry.id); } } : {}),
    addTimelineRenderer(entry) { renderers.set(entry.kind, entry); return () => renderers.delete(entry.kind); },
    rpc: (contract, input) => rpc(contract.name, contract.input.parse(input)),
    ...(footer ? { addChatFooterItem(entry) { footers.set(entry.id, entry); return () => footers.delete(entry.id); } } : {}),
  };
  return { renderers, footers, pills, client };
}

/** Render the timeline rows the server transformer makes from one bridge item. */
async function rows(t, renderers, raw, agentId = "session", colors = light) {
  const views = [];
  for (const update of itemUpdates(parseItem(raw))) {
    if (update.item.type !== "plugin") continue;
    const { Component, schema } = renderers.get(update.item.kind);
    let view;
    await act(() => {
      view = create(React.createElement(Component, {
        agentId, theme: { colors }, host: { id: "h", label: "h" }, layout: { compact: false, platform: "web" }, timestamp: new Date(0),
        item: { type: "plugin", kind: update.item.kind, version: update.item.version, data: schema.parse(update.item.data) },
      }));
    });
    t.after(() => act(() => view.unmount()));
    views.push(view);
  }
  return views;
}

/**
 * Mock the clock the views read (`useNowSecs`: `Date.now` and its
 * one-minute `setInterval`) from the real time; returns that time in seconds.
 * `t.mock.timers.tick(ms)` then advances it and fires the re-render.
 */
function clock(t, more = []) {
  const start = Math.floor(Date.now() / 1000) * 1000;
  t.mock.timers.enable({ apis: ["setInterval", "Date", ...more], now: start });
  t.mock.method(performance, "now", () => Date.now() - start);
  return start / 1000;
}

const base = (fields) => ({ v: 1, id: hex(9), channel, root, at: 1_000, author: sam, role: "person", name: "Sam", owner: null, ownerName: null, colorKey: sam, ...fields });
const textOf = (node) => node.children.map((child) => (typeof child === "string" ? child : textOf(child))).join("");
/** The text of each outermost Text: nested Text joins its parent's. */
const texts = (view) => view.root.findAll((node) => node.type === "Text" && node.parent?.type !== "Text").map(textOf);

test("person bubbles in each person's color, the viewer's own on the right, with names and roles in words", async (t) => {
  const { renderers, client } = contributed();
  contributeThreadView(client, () => null);
  for (const colors of [light, dark]) {
    const [view] = await rows(t, renderers, base({ type: "message", body: "<b>hi</b> **there**" }), "session", colors);
    const bubble = view.root.find((node) => node.props.testID === "buzz-person-message");
    const shade = personColor(sam, colors);
    assert.ok(view.root.findAll((node) => node.props.style?.some?.((style) => style?.borderColor === shade && style?.backgroundColor === `${shade}1a`)).length > 0);
    assert.deepEqual(texts(view), ["Sam", "Person"]);
    assert.equal(view.root.find((node) => node.type === "Markdown").props.children, "\\<b>hi\\</b> **there**", "no raw HTML reaches Markdown");
    assert.equal(view.root.find((node) => node.props.accessibilityRole === "header").props.accessibilityLabel, "Sam, Person");
    assert.ok(bubble);
  }
  const [own] = await rows(t, renderers, base({ type: "message", role: "you", author: owner, owner, ownerName: "You", colorKey: owner, body: "ok" }));
  assert.deepEqual(texts(own), ["You", "You"]);
  const row = own.root.find((node) => node.props.testID === "buzz-person-message");
  assert.ok(row.props.style.some((style) => style?.alignSelf === "flex-end"));
});

test("agent replies are Markdown with the owner's color and whose agent they are", async (t) => {
  const { renderers, client } = contributed();
  contributeThreadView(client, () => null);
  const [mine] = await rows(t, renderers, base({ type: "message", role: "agent", author: hex(3), name: "Atlas", owner, ownerName: "You", colorKey: owner, body: "## Done" }));
  const reply = mine.root.find((node) => node.props.testID === "buzz-agent-reply");
  assert.equal(reply.props.style.find((style) => style?.borderLeftColor).borderLeftColor, personColor(owner, light));
  assert.deepEqual(texts(mine), ["Atlas", "Your agent"]);
  assert.equal(mine.root.find((node) => node.props.accessibilityRole === "header").props.accessibilityLabel, "Atlas, Agent, Your agent");
  const [theirs] = await rows(t, renderers, base({ type: "message", role: "agent", author: hex(4), name: "Scout", owner: sam, ownerName: "Sam", colorKey: sam, body: "ok" }));
  assert.deepEqual(texts(theirs), ["Scout", "Sam's agent"]);
});

test("summary, Private and control rows are text, and a run of tool calls starts with the agent's chip", async (t) => {
  const { renderers, client } = contributed();
  contributeThreadView(client, () => null);
  const now = clock(t);
  const [summary] = await rows(t, renderers, base({ type: "progress", at: now - 60, author: hex(4), name: "Scout", owner: sam, ownerName: "Sam", role: "agent", state: "working", reason: "", text: "Reproduced the flaky test" }));
  assert.deepEqual(texts(summary), ["Scout · summary · working · Reproduced the flaky test · 1m ago"]);
  // Freshness is decided when the row renders: the same item, eleven minutes on, is Unknown.
  await act(() => t.mock.timers.tick(660_000));
  assert.deepEqual(texts(summary), ["Scout · summary · unknown: no fresh progress · 12m ago"]);
  const [placeholder] = await rows(t, renderers, base({ type: "private", role: "agent", name: "Atlas", owner: avery, ownerName: "Avery", colorKey: avery, reason: "owner keeps activity private" }));
  assert.deepEqual(texts(placeholder), ["Atlas · Private: activity is not shared in this channel."]);
  const [control] = await rows(t, renderers, base({ type: "control", name: "Avery", author: avery, colorKey: avery, action: "stop" }));
  assert.deepEqual(texts(control), ["Avery paused all agents"]);
  const [chip] = await rows(t, renderers, base({ type: "tool", id: `tool:${hex(3)}:c1`, role: "agent", author: hex(3), name: "Atlas", owner, ownerName: "You", colorKey: owner, burst: true, callId: "c1", title: "Run tests", status: "in_progress" }));
  assert.deepEqual(texts(chip), ["Atlas", "Your agent", "Tool calls"]);
  assert.deepEqual([...renderers.keys()].sort(), Object.values(KINDS).sort());
});

test("an early post stays mounted and appears once when its route arrives", async (t) => {
  const { renderers, client } = contributed();
  contributeThreadView(client, () => null);
  const agents = globalThis.threadViewAgents;
  agents.early = { provider: "buzz-threads", metadata: {} };
  t.after(() => { delete agents.early; });
  const [view] = await rows(t, renderers, base({ type: "message", body: "First" }), "early");
  assert.equal(view.toJSON(), null);
  const { type, props } = view.root;
  for (const [agent, count] of [[agents.elsewhere, 0], [agents.session, 1], [agents.session, 1], [agents.elsewhere, 0]]) {
    agents.early = agent;
    await act(() => view.update(React.createElement(type, props)));
    assert.equal(view.root.findAll((node) => node.type === "Markdown" && node.props.children === "First").length, count);
  }
});

test("renderer route check: an item of another channel or root, or in a session without the route, renders nothing", async (t) => {
  const { renderers, client } = contributed();
  contributeThreadView(client, () => null);
  const message = base({ type: "message", body: "secret" });
  for (const [raw, agentId] of [
    [{ ...message, channel: otherChannel }, "session"],
    [{ ...message, root: hex(2) }, "session"],
    [message, "elsewhere"],
    [message, "unrecorded"],
    [message, "native"],
  ]) {
    const [view] = await rows(t, renderers, raw, agentId);
    assert.equal(view.toJSON(), null, `${agentId}: ${JSON.stringify(raw).slice(0, 80)}`);
  }
  const [shown] = await rows(t, renderers, message, "session");
  assert.notEqual(shown.toJSON(), null);
});

/** A snapshot of one thread of Avery and Sam, as `createActivity` publishes it. */
function snapshotOf(thread, refreshedAt) {
  return { status: "live", refreshedAt, error: null, channels: [{ channel, name: "team", directory: "team", path: "/w/team", people: [], threads: [thread] }] };
}

/** A strip that re-renders with each snapshot `set` gives it. */
async function strip(t, { rpc, actions } = {}) {
  const { footers, client } = contributed({ rpc });
  let snapshot = null;
  contributeThreadView(client, () => snapshot, actions);
  const { Component } = footers.get("buzz-thread-roster");
  let view;
  await act(() => { view = create(React.createElement(Component, { agentId: "session", theme: { colors: light } })); });
  t.after(() => act(() => view.unmount()));
  const set = (next) => act(() => { snapshot = next; view.update(React.createElement(Component, { agentId: "session", theme: { colors: light } })); });
  const button = (label) => view.root.findAll((node) => node.props.accessibilityRole === "button" && node.props.accessibilityLabel === label)[0] ?? null;
  return { view, set, button, all: () => texts(view), Component };
}

test("roster strip: people and agents in words, Meeting and Paused chips, and Pause all agents with a confirmation", async (t) => {
  const now = clock(t);
  const calls = [];
  const thread = {
    root, messages: 3, people: ["Avery", "Sam"], starter: { pubkey: avery, name: "Avery" }, participants: [{ pubkey: avery, name: "Avery" }, { pubkey: sam, name: "Sam" }],
    openable: true, lastAt: 1, lastAuthor: "Sam", lastPreview: "", meeting: true, paused: null,
    agents: [
      { pubkey: hex(5), name: "Atlas", owner: { pubkey: avery, name: "Avery" }, state: "private", reason: "owner keeps activity private", source: null, at: null, text: "" },
      { pubkey: hex(6), name: "Scout", owner: { pubkey: sam, name: "Sam" }, state: "working", reason: "", source: "summary", at: now - 60, text: "x" },
    ],
  };
  const { set, button, all, view, Component } = await strip(t, { rpc: async (name, input) => { calls.push([name, input]); return { accepted: true, action: input.action }; } });
  await set(snapshotOf(thread, 1));
  assert.ok(all().includes("● Avery: Atlas private"), all().join("|"));
  assert.ok(all().includes("● Sam: Scout working"));
  assert.ok(all().includes("Meeting"));
  // Pressing asks first; Cancel sends nothing.
  await act(() => button("Pause all agents").props.onPress());
  assert.ok(all().includes("Pause every agent in this thread?"));
  await act(() => button("Cancel").props.onPress());
  assert.equal(calls.length, 0);
  await act(() => button("Pause all agents").props.onPress());
  await act(async () => { button("Pause all agents now").props.onPress(); });
  assert.deepEqual(calls, [["thread.control", { channel, root, action: "stop" }]]);
  // Sent is not paused: the strip says the pause is pending and claims nothing the snapshot does not show.
  const pending = () => all().filter((text) => text === "Pause pending" || text === "Resume pending");
  assert.deepEqual(pending(), ["Pause pending"]);
  assert.ok(all().includes("Pause sent. The roster shows it after its next update."));
  assert.ok(!all().some((text) => text.startsWith("Paused by")));
  assert.equal(button("Resume"), null);
  assert.ok(button("Pause all agents"));
  assert.ok(all().includes("● Sam: Scout working"));
  // The first newer snapshot may have been read before the stop: still pending.
  await set(snapshotOf(thread, 2));
  assert.deepEqual(pending(), ["Pause pending"]);
  // The snapshot shows the stop as `humanPause` counts it: the daemon gateway's stop is its owner's.
  await set(snapshotOf({ ...thread, paused: { pubkey: avery, name: "Avery" } }, 3));
  assert.ok(all().includes("Paused by Avery"));
  assert.deepEqual(pending(), []);
  assert.ok(all().includes("● Sam: Scout paused"), "a working agent in a paused thread shows paused");
  assert.equal(button("Pause all agents"), null);
  await act(async () => { button("Resume").props.onPress(); });
  assert.deepEqual(calls.at(-1), ["thread.control", { channel, root, action: "resume" }]);
  // Resume is pending too: the thread stays Paused by Avery until the snapshot shows the resume.
  assert.deepEqual(pending(), ["Resume pending"]);
  assert.ok(all().includes("Paused by Avery"));
  assert.ok(button("Resume"));
  // Two newer snapshots still show the pause: the strip says so instead of waiting forever.
  await set(snapshotOf({ ...thread, paused: { pubkey: avery, name: "Avery" } }, 4));
  assert.deepEqual(pending(), ["Resume pending"]);
  await set(snapshotOf({ ...thread, paused: { pubkey: sam, name: "Sam" } }, 5));
  assert.deepEqual(pending(), []);
  assert.ok(all().includes("The thread still shows the pause; try again."));
  // Someone else's newer control is what the strip shows.
  assert.ok(all().includes("Paused by Sam"));
  assert.ok(button("Resume"));
  await set(snapshotOf(thread, 6));
  assert.ok(!all().some((text) => text.startsWith("Paused by") || text.includes("try again")));
  // Freshness is decided at render time, and the strip re-renders each minute without a new snapshot.
  await act(() => t.mock.timers.tick(660_000));
  assert.ok(all().includes("● Sam: Scout unknown: no fresh progress"), all().join("|"));
  // Every button has its own accessible name.
  for (const node of view.root.findAll((node) => node.props.accessibilityRole === "button")) assert.ok(node.props.accessibilityLabel);
  // Another provider's session shows no strip.
  let other;
  await act(() => { other = create(React.createElement(Component, { agentId: "native", theme: { colors: light } })); });
  t.after(() => act(() => other.unmount()));
  assert.equal(other.toJSON(), null);
});

test("a pause the snapshot never shows is not claimed: the strip says the agents may still be running", async (t) => {
  const thread = {
    root, messages: 1, people: ["Avery"], starter: { pubkey: avery, name: "Avery" }, participants: [{ pubkey: avery, name: "Avery" }],
    openable: true, lastAt: 1, lastAuthor: "Avery", lastPreview: "", meeting: false, paused: null, agents: [],
  };
  const { set, button, all } = await strip(t);
  await set(snapshotOf(thread, 1));
  await act(() => button("Pause all agents").props.onPress());
  await act(async () => { button("Pause all agents now").props.onPress(); });
  // A refresh published while the CLI ran counts as the first newer snapshot.
  await set(snapshotOf(thread, 2));
  assert.ok(all().includes("Pause pending"));
  // The second newer one still has no human stop (for example, the gateway is not live): not paused.
  await set(snapshotOf(thread, 3));
  assert.ok(!all().includes("Pause pending"));
  assert.ok(all().includes("The thread does not show the pause. The agents may still be running; try again."));
  assert.ok(button("Pause all agents"));
  assert.equal(button("Resume"), null);
});

/** A thread of Avery and Sam with one agent each, in a live snapshot. */
function actionsSnapshot() {
  const fresh = Math.floor(Date.now() / 1000) - 60;
  const thread = {
    root, messages: 3, people: ["Avery", "Sam"], starter: { pubkey: avery, name: "Avery" }, participants: [{ pubkey: avery, name: "Avery" }, { pubkey: sam, name: "Sam" }],
    openable: true, lastAt: 1, lastAuthor: "Sam", lastPreview: "", meeting: true, paused: null,
    agents: [
      { pubkey: hex(5), name: "Atlas", owner: { pubkey: avery, name: "Avery" }, state: "working", reason: "", source: "summary", at: fresh, text: "x" },
      { pubkey: hex(6), name: "Scout", owner: { pubkey: sam, name: "Sam" }, state: "working", reason: "", source: "summary", at: fresh, text: "x" },
    ],
  };
  return { status: "live", refreshedAt: 1, error: null, channels: [{ channel, name: "team", directory: "team", path: "/w/team", people: [], threads: [thread] }] };
}

async function footerJson(t, actions) {
  const { footers, client } = contributed();
  const snapshot = actionsSnapshot();
  if (actions === undefined) contributeThreadView(client, () => snapshot);
  else contributeThreadView(client, () => snapshot, actions);
  const { Component } = footers.get("buzz-thread-roster");
  let view;
  await act(() => { view = create(React.createElement(Component, { agentId: "session", theme: { colors: light } })); });
  t.after(() => act(() => view.unmount()));
  return JSON.stringify(view.toJSON());
}

test("roster actions: with no callbacks, or none that apply, the strip renders as before", async (t) => {
  const today = await footerJson(t, undefined);
  assert.ok(!today.includes("buzz-thread-agent-action") && !today.includes("buzz-thread-add") && !today.includes("buzz-thread-action-status"));
  assert.equal(await footerJson(t, {}), today);
  assert.equal(await footerJson(t, { viewer: sam }), today);
  // Callbacks without a viewer are never asked.
  const never = () => { throw new Error("asked without a viewer"); };
  assert.equal(await footerJson(t, { agentAction: never, addAction: never }), today);
  // Callbacks that return null for this viewer change nothing.
  assert.equal(await footerJson(t, { viewer: avery, agentAction: () => null, addAction: () => null }), today);
});

test("roster actions: one primary action per agent row for its viewer, and Add people or agents, call their RPCs", async (t) => {
  const calls = [];
  const setup = { name: "agent.setup", input: { parse: (value) => value } };
  const invite = { name: "thread.invite", input: { parse: (value) => value } };
  const actions = (viewer) => ({
    viewer,
    // Only the viewer's own agents get a setup action.
    agentAction: (agent, who) => (agent.owner?.pubkey === who ? { label: "Set up", rpc: setup, args: { agent: agent.pubkey } } : null),
    addAction: (thread, who) => (who === sam ? { label: "Add people or agents", rpc: invite } : null),
  });
  let fail = false;
  const { footers, client } = contributed({ rpc: async (name, input) => {
    calls.push([name, input]);
    if (fail) throw new Error("Setup is not available.");
    return { accepted: true };
  } });
  const snapshot = actionsSnapshot();
  contributeThreadView(client, () => snapshot, actions(sam));
  const { Component } = footers.get("buzz-thread-roster");
  let view;
  await act(() => { view = create(React.createElement(Component, { agentId: "session", theme: { colors: light } })); });
  t.after(() => act(() => view.unmount()));
  const buttons = () => view.root.findAll((node) => node.props.accessibilityRole === "button").map((node) => node.props.accessibilityLabel);
  const button = (label) => view.root.find((node) => node.props.accessibilityRole === "button" && node.props.accessibilityLabel === label);
  // Sam sees a setup action on Scout only, and the add entry.
  assert.deepEqual(view.root.findAll((node) => node.props.testID === "buzz-thread-agent-action").length, 1);
  assert.ok(buttons().includes("Set up: Scout"));
  assert.ok(!buttons().includes("Set up: Atlas"));
  assert.ok(buttons().includes("Add people or agents"));
  assert.ok(texts(view).includes("● Sam: Scout working"), "the roster line stays");
  await act(async () => { button("Set up: Scout").props.onPress(); });
  assert.deepEqual(calls, [["agent.setup", { agent: hex(6) }]]);
  assert.ok(texts(view).includes("Set up: sent."));
  await act(async () => { button("Add people or agents").props.onPress(); });
  assert.deepEqual(calls.at(-1), ["thread.invite", { channel, root }]);
  fail = true;
  await act(async () => { button("Set up: Scout").props.onPress(); });
  assert.ok(texts(view).includes("Setup is not available."));
  assert.ok(button("Set up: Scout"), "a failed action keeps its button");
  for (const label of buttons()) assert.ok(label);

  // Avery's app shows Avery's action on Atlas, and no add entry.
  const other = contributed();
  contributeThreadView(other.client, () => snapshot, actions(avery));
  let averyView;
  await act(() => { averyView = create(React.createElement(other.footers.get("buzz-thread-roster").Component, { agentId: "session", theme: { colors: light } })); });
  t.after(() => act(() => averyView.unmount()));
  const averyButtons = averyView.root.findAll((node) => node.props.accessibilityRole === "button").map((node) => node.props.accessibilityLabel);
  assert.ok(averyButtons.includes("Set up: Atlas"));
  assert.ok(!averyButtons.includes("Set up: Scout"));
  assert.ok(!averyButtons.includes("Add people or agents"));
});

test("phone width: two people, each with their own selected agent, get wrapping rows and their own action only", async (t) => {
  // react-test-renderer has no layout engine: this checks what decides wrapping at a narrow width (no
  // fixed widths, no truncated lines, wrapping action rows, 44 pt targets), not pixels.
  const select = { name: "agent.select", input: { parse: (value) => value } };
  const actions = (viewer) => ({ viewer, agentAction: (agent, who) => (agent.owner?.pubkey === who ? { label: "Selected agent", rpc: select, args: { agent: agent.pubkey } } : null) });
  const snapshot = actionsSnapshot();
  for (const [viewer, mine, theirs] of [[avery, "Atlas", "Scout"], [sam, "Scout", "Atlas"]]) {
    const { footers, client } = contributed();
    contributeThreadView(client, () => snapshot, actions(viewer));
    const { Component } = footers.get("buzz-thread-roster");
    let view;
    await act(() => {
      view = create(React.createElement("View", { style: { width: 320 } },
        React.createElement(Component, { agentId: "session", theme: { colors: light }, layout: { compact: true, platform: "ios" } })));
    });
    t.after(() => act(() => view.unmount()));
    const lines = texts(view);
    assert.ok(lines.includes("● Avery: Atlas working") && lines.includes("● Sam: Scout working"), lines.join("|"));
    const buttons = view.root.findAll((node) => node.props.accessibilityRole === "button");
    const labels = buttons.map((node) => node.props.accessibilityLabel);
    assert.deepEqual(labels, [`Selected agent: ${mine}`, "Pause all agents"]);
    assert.ok(!labels.includes(`Selected agent: ${theirs}`));
    assert.equal(new Set(labels).size, labels.length, "one owner per label");
    for (const button of buttons) {
      const style = button.props.style({ pressed: false }).flat().reduce((all, part) => ({ ...all, ...part }), {});
      assert.ok(style.minHeight >= 44, "touch target");
    }
    const flat = (style) => [style].flat(Infinity).filter(Boolean).reduce((all, part) => ({ ...all, ...part }), {});
    const footer = view.root.find((node) => node.props.testID === "buzz-thread-footer");
    for (const node of footer.findAll((node) => node.type === "View" || node.type === "Text")) {
      const style = flat(node.props.style);
      assert.equal(style.width, undefined, "no fixed width inside the strip");
      assert.equal(node.props.numberOfLines, undefined, "no truncated roster text");
    }
    for (const row of footer.findAll((node) => node.props.testID === "buzz-thread-agent-action")) assert.equal(flat(row.props.style).flexWrap, "wrap");
  }
});

test("a failed pause says so and keeps the button", async (t) => {
  const { footers, client } = contributed({ rpc: async () => { throw new Error("Ghost Kitchen did not confirm the pause."); } });
  contributeThreadView(client, () => null);
  const { Component } = footers.get("buzz-thread-roster");
  let view;
  await act(() => { view = create(React.createElement(Component, { agentId: "session", theme: { colors: light } })); });
  t.after(() => act(() => view.unmount()));
  const button = (label) => view.root.find((node) => node.props.accessibilityRole === "button" && node.props.accessibilityLabel === label);
  await act(() => button("Pause all agents").props.onPress());
  await act(async () => { button("Pause all agents now").props.onPress(); });
  assert.ok(texts(view).includes("Ghost Kitchen did not confirm the pause."));
  assert.ok(button("Pause all agents"));
});

test("an app without renderers or chat footers registers nothing and keeps the plain rows", () => {
  const cleanup = contributeThreadView({}, () => null);
  cleanup();
  const { footers, renderers, client } = contributed({ footer: false });
  contributeThreadView(client, () => null);
  assert.equal(footers.size, 0);
  assert.equal(renderers.size, Object.keys(KINDS).length);
});

// The server entry against the real SDK of the Paseo under test: a fake
// runAcpProvider hid that `@getpaseo/plugin/server` does not export it.
test("the plugin's server entry registers buzz-threads through the real @getpaseo/plugin/server/acp", async () => {
  const { metafile } = await build({
    entryPoints: [fileURLToPath(new URL("./channels/index.server.ts", import.meta.url))],
    bundle: true, write: false, metafile: true, platform: "node", format: "esm", packages: "external",
  });
  const sdk = new Set(Object.values(metafile.inputs).flatMap(({ imports }) => imports)
    .filter(({ path }) => path.startsWith("@getpaseo/plugin")).map(({ path }) => path));
  assert.ok(sdk.has("@getpaseo/plugin/server/acp"), [...sdk].join(", "));
  const real = async (specifier) => import(pathToFileURL(load.resolve(specifier)).href);
  for (const specifier of sdk) await real(specifier);
  const acp = await real("@getpaseo/plugin/server/acp");
  const registered = [];
  assert.equal(registerThreadsProvider({ registerProvider: (provider) => registered.push(provider) }, acp, "a".repeat(64)), true);
  assert.deepEqual(registered.map(({ id, label, icon, launchWrap }) => [id, label, icon, launchWrap]),
    [["buzz-threads", THREADS_LABEL, undefined, true]]);
  assert.equal(typeof registered[0].connect, "function");
  assert.equal((await real("@getpaseo/plugin/server")).runAcpProvider, undefined);
});

// The "In this thread" composer pill and its roster popover (client/thread-pill.tsx), on apps with composer pills.
const taylor = { pubkey: owner, name: "Taylor" }, graham = { pubkey: sam, name: "Graham" }, priya = { pubkey: avery, name: "Priya" };
// Activity sharing is per owner and channel, so the private agent has its own owner.
const morgan = { pubkey: hex(0xd), name: "Morgan" };
function meetingThread(now, extra = {}) {
  return {
    root, messages: 9, people: ["Taylor", "Graham", "Priya"], starter: graham, participants: [graham, taylor, priya, morgan],
    openable: true, lastAt: now, lastAuthor: "Graham", lastPreview: "", meeting: true, pauseKnown: true, paused: null,
    agents: [
      { pubkey: hex(0x10), name: "Tyr", owner: taylor, state: "needs-you", reason: "", source: "summary", at: now - 60, text: "Ship behind a flag, or wait for the migration?" },
      { pubkey: hex(0x11), name: "Loki", owner: graham, state: "working", reason: "", source: "summary", at: now - 60, text: "Bisecting" },
      { pubkey: hex(0x12), name: "Scout", owner: morgan, state: "private", reason: "owner keeps activity private", source: null, at: null, text: "" },
    ],
    ...extra,
  };
}

/** The pill of `agentId`'s tab, its popover once opened, and setters for the snapshot and inbox. */
async function pillOf(t, { compact = true, useRead, registered = false, rpc = async () => ({ accepted: true }), viewer = owner, canPost = true, names = ["Tyr"], role = () => "member", members, inbox = null, agentId = "session" } = {}) {
  const calls = [];
  const { pills, client, renderers } = contributed({
    pill: true,
    rpc: async (name, input) => {
      calls.push([name, input]);
      if (name === load(output).contracts.linkedRuns?.name) return rpc(name, input);
      if (name === "channel.role") return { role: await role() };
      if (name === "channel.members" && members) return members();
      if (name === "channel.members") return { members: [...names.map((name, i) => ({ name, pubkey: hex(0x10 + i), role: "bot" })), { pubkey: avery, name: "Priya", role: "guest" }, { pubkey: owner, name: "Taylor", role: role() }] };
      return { marker: { epoch: "a", sequence: name === "thread.control" ? 2 : calls.length }, ...await rpc(name, input) };
    },
  });
  let snapshot = null, inboxSnapshot = inbox;
  const subscriptions = new Map();
  const add = () => () => {};
  const register = registered ? load(output).contribute : load(output).registerClient;
  const cleanup = useRead || registered ? register({
    ...client, addScreen: add, addComposerItem: add, addSidebarHeaderItem: add, addWorkspaceRowBadgeItem: add,
    subscribe({ name }, _, receive) {
      assert.ok(!subscriptions.has(name));
      subscriptions.set(name, receive);
      return () => subscriptions.delete(name);
    },
  }, useRead) : contributeThreadView(client, () => snapshot, {}, () => inboxSnapshot);
  t.after(cleanup);
  const { Component } = pills.get("buzz-thread");
  let Popover = null, closed = 0;
  const host = { theme: { colors: dark }, host: { id: "h", label: "h" }, layout: { compact, platform: compact ? "ios" : "web" }, workspaceId: "w", agentId };
  const props = { ...host, openScreen: () => {}, openPopover: (Content) => { Popover = Content; } };
  let pill, popover = null;
  await act(async () => { pill = create(React.createElement(Component, props)); });
  t.after(() => act(() => { pill.unmount(); popover?.unmount(); }));
  const rerender = async () => {
    pill.update(React.createElement(Component, props));
    if (popover) popover.update(React.createElement(Popover, { ...host, close: () => { closed++; }, openScreen: () => {} }));
  };
  const set = (thread, refreshedAt, extra = {}) => act(async () => {
    snapshot = { status: "live", refreshedAt, marker: { epoch: "a", sequence: 1 }, error: null, viewer, ...extra,
      channels: [{ channel, name: "team", directory: "team", path: "/w/team", people: [], threads: thread ? [thread] : [], ...(canPost === undefined ? {} : { canPost }) }] };
    subscriptions.get("channels.activity")?.(snapshot);
    await rerender();
  });
  const open = async () => {
    if (popover) await act(() => popover.unmount());
    await act(async () => { pill.root.findByType("ComposerPill").props.onPress(); });
    assert.ok(Popover, "pressing the pill opens the popover");
    await act(async () => { popover = create(React.createElement(Popover, { ...host, close: () => { closed++; }, openScreen: () => {} })); });
  };
  const label = () => pill.toJSON()?.props?.label ?? null;
  const inPopover = () => texts(popover);
  const button = (name) => popover.root.findAll((node) => node.props.accessibilityRole === "button" && node.props.accessibilityLabel === name)[0] ?? null;
  const dismiss = () => act(async () => { popover.unmount(); popover = null; });
  return { cleanup, renderers, subscriptions, set, open, dismiss, label, pill: () => pill, popover: () => popover, inPopover, button, calls, closed: () => closed, rerender };
}

test("pill: shows only on a Ghost Kitchen thread tab, says the thread's state at a glance, and its roster opens as a popover", async (t) => {
  const now = clock(t);
  for (const other of ["native", "unrecorded"]) {
    const hidden = await pillOf(t, { agentId: other });
    await hidden.set(meetingThread(now), now * 1000);
    assert.equal(hidden.pill().toJSON(), null, `no pill on the ${other} tab`);
  }
  const { set, open, label, pill, inPopover, calls } = await pillOf(t);
  await set(meetingThread(now), now * 1000);
  assert.equal(label(), "1 for you");
  assert.equal(pill().toJSON().props.title, "In this thread: Tyr asks you");
  assert.equal(pill().toJSON().props.icon, "MessageCircleQuestion");
  await open();
  const lines = inPopover();
  assert.ok(lines.includes("4 people · 3 agents"), lines.join("|"));
  assert.ok(lines.includes("Tyr waiting on you · Loki working · 1 private"));
  assert.ok(lines.includes("Loki · working · summary 1m ago"));
  assert.ok(lines.includes("Morgan keeps activity private. Only replies are shared."));
  assert.ok(lines.includes("Graham shares progress summaries. Tool calls stay private."));
  assert.ok(lines.some((line) => line.includes("Priya") && line.includes("guest, reads only")));
  assert.deepEqual(calls[0], ["channel.members", { channel }], "guest marks come from channel roles");
});

test("pill: Reply in the roster closes it and puts @agent in the tab's composer", async (t) => {
  const now = clock(t);
  const inserted = [];
  let focused = 0;
  globalThis.threadViewComposers = { session: [{ prompt: "", insertText: (text) => inserted.push(text), focus: async () => { focused++; } }] };
  t.after(() => { delete globalThis.threadViewComposers; });
  const { set, open, button, closed } = await pillOf(t);
  await set(meetingThread(now), now * 1000);
  await open();
  await act(async () => { await button("Reply to Tyr").props.onPress(); });
  assert.deepEqual([inserted, focused, closed()], [["@Tyr "], 1, 1]);
});

test("pill: choices are editable drafts only for a current question the member owes", async (t) => {
  const now = clock(t);
  const inserted = [];
  globalThis.threadViewComposers = { session: [{ prompt: "", insertText: (text) => inserted.push(text), focus: async () => {} }] };
  t.after(() => { delete globalThis.threadViewComposers; });
  const thread = meetingThread(now);
  thread.agents[0].text = "Rollout? A) Small group (recommended) B) Everyone C) Wait";
  const view = await pillOf(t);
  await view.set(thread, now * 1000);
  await view.open();
  const tap = (name) => act(async () => { view.button(name).props.onPress(); });
  await tap("Review answers for Tyr");
  assert.ok(view.button("Draft reply to Tyr · A · Small group · Recommended"));
  assert.ok(view.button("Draft reply to Tyr · C · Wait"));
  assert.ok(view.button("Write my own reply to Tyr"));
  assert.deepEqual(inserted, []);
  await tap("Draft reply to Tyr · B · Everyone");
  assert.deepEqual(inserted, ["@Tyr Everyone"]);
  assert.equal(view.closed(), 1);
  for (const options of [{ role: () => "guest" }, { canPost: false }, { viewer: graham }]) {
    const denied = await pillOf(t, options);
    await denied.set(thread, now * 1000);
    await denied.open();
    assert.equal(denied.button("Review answers for Tyr"), null);
  }
});

test("pill: a summary cut at whitespace never offers an incomplete answer", async (t) => {
  const now = clock(t);
  const thread = meetingThread(now);
  thread.agents[0].text = ("x".repeat(258) + " A) Pilot B) Everyone except UK").slice(0, 280);
  const view = await pillOf(t);
  await view.set(thread, now * 1000);
  await view.open();
  assert.equal(view.button("Review answers for Tyr"), null);
  assert.ok(view.button("Reply to Tyr"));
});

test("pill: stale inbox removes open mention choices even with live activity", async (t) => {
  const now = clock(t);
  const mention = { channel, root_id: root, owner_mention: {
    event_id: hex(0x99), event_time: now - 30, author: hex(0x11), preview: "@Graham Region? A) West B) East", unread: true,
  } };
  const inbox = { status: "live", supported: true, items: [mention] };
  const view = await pillOf(t, { viewer: sam, inbox });
  await view.set(meetingThread(now), now * 1000);
  await view.open();
  await act(async () => { view.button("Review answers for Loki").props.onPress(); });
  assert.ok(view.button("Draft reply to Loki · A · West"));
  inbox.status = "stale";
  await view.set(meetingThread(now), now * 1000);
  assert.equal(view.button("Draft reply to Loki · A · West"), null);
  assert.equal(view.button("Review answers for Loki"), null);
  assert.ok(view.button("Reply to Loki"));
});

test("pill: writing a custom answer preserves the draft and a changed question closes the old choices", async (t) => {
  const now = clock(t);
  const inserted = [];
  globalThis.threadViewComposers = { session: [{ prompt: "My draft", insertText: (text) => inserted.push(text), focus: async () => {} }] };
  t.after(() => { delete globalThis.threadViewComposers; });
  const view = await pillOf(t);
  const thread = meetingThread(now);
  thread.agents[0].text = "Format? 1. CSV 2. JSON";
  await view.set(thread, now * 1000);
  await view.open();
  const tap = (name) => act(async () => { view.button(name).props.onPress(); });
  await tap("Review answers for Tyr");
  assert.ok(view.button("Draft reply to Tyr · 1 · CSV"));
  const changed = meetingThread(now);
  changed.agents[0].text = "Region? 1. West 2. East";
  await view.set(changed, now * 1000);
  assert.equal(view.button("Draft reply to Tyr · 1 · CSV"), null);
  await tap("Review answers for Tyr");
  await tap("Write my own reply to Tyr");
  assert.deepEqual(inserted, [" @Tyr "]);
});

test("pill: a tapped mention leads, and another owner's question never says you", async (t) => {
  const now = clock(t);
  const mention = {
    type: "thread", channel, root_id: root, latest_event_id: hex(0x99), latest_event_time: now - 30,
    mentioning_author: hex(0x11), mentioned_key: sam, preview: "@Graham can I drop the 0.19 test matrix?", unread: true,
  };
  mention.owner_mention = { event_id: mention.latest_event_id, event_time: mention.latest_event_time, author: mention.mentioning_author, preview: mention.preview, unread: true };
  const { focusQuestion } = load(output);
  const { set, open, pill, inPopover } = await pillOf(t, { viewer: sam, inbox: { status: "live", error: null, supported: true, items: [mention] } });
  await act(async () => { focusQuestion({ channel, root, eventId: hex(0x99) }); });
  t.after(() => focusQuestion(null));
  await set(meetingThread(now), now * 1000);
  assert.equal(pill().toJSON().props.title, "In this thread: Loki asks you");
  await open();
  assert.ok(inPopover().includes("Loki asks you · from your mention"), inPopover().join("|"));
  assert.ok(inPopover().includes("Tyr is waiting on Taylor"));
});

test("pill: Pause all only in the roster, confirmed, pending until a later read shows it, then Resume", async (t) => {
  const now = clock(t);
  const { set, open, label, button, inPopover, calls, pill } = await pillOf(t);
  await set(meetingThread(now), now * 1000);
  await open();
  await act(() => button("Pause all agents in this thread").props.onPress());
  assert.ok(inPopover().includes("Pause every agent in this thread?"));
  await act(async () => { button("Pause all agents now").props.onPress(); });
  assert.deepEqual(calls.at(-1), ["thread.control", { channel, root, action: "stop" }]);
  assert.equal(label(), "Pausing…");
  assert.ok(inPopover().includes("Pause sent. Checking the thread…"));
  assert.equal(button("Pause all agents in this thread"), null, "no second press while pending");
  // A snapshot read before the send proves nothing; one read after it does.
  await set(meetingThread(now, { paused: taylor }), now * 1000 + 100000);
  assert.equal(label(), "Pausing…");
  await set(meetingThread(now, { paused: taylor }), Date.now() - 10000, { marker: { epoch: "a", sequence: 3 } });
  assert.equal(label(), "Paused");
  assert.equal(pill().toJSON().props.title, "In this thread: paused by you");
  assert.ok(button("Resume the agents in this thread"));
});

test("pill: a pause the thread never shows ends as not confirmed by the deadline, never pending forever", async (t) => {
  const now = clock(t);
  const { set, open, label, button, inPopover } = await pillOf(t);
  await set(meetingThread(now), now * 1000);
  await open();
  await act(() => button("Pause all agents in this thread").props.onPress());
  await act(async () => { button("Pause all agents now").props.onPress(); });
  assert.equal(label(), "Pausing…");
  await act(async () => { t.mock.timers.tick(61_000); });
  assert.equal(label(), "Not confirmed");
  assert.ok(inPopover().some((line) => line.includes("may still be running")), inPopover().join("|"));
  assert.ok(button("Pause all agents in this thread"), "the control can be sent again");
});

test("pill: a thread quiet for more than 7 days is read on its own, or says why it can't be", async (t) => {
  // The follow-up reads after a control are timeouts.
  const now = clock(t, ["setTimeout"]);
  let available = true;
  const quiet = meetingThread(now - 9 * 86400, { paused: graham });
  const { set, label, open, inPopover, calls, button, pill } = await pillOf(t, {
    rpc: async (name) => (name === "thread.state"
      ? (available ? { available: true, readAt: Date.now(), thread: quiet } : { available: false, readAt: Date.now(), reason: "Ghost Kitchen could not read this thread" })
      : { accepted: true, action: "stop" }),
  });
  await set(null, now * 1000);
  assert.deepEqual(calls.filter(([name]) => name === "thread.state"), [["thread.state", { channel, root }]]);
  assert.equal(pill().toJSON().props.title, "In this thread: paused by Graham");
  await open();
  assert.ok(inPopover().some((line) => line.includes("full thread history")), inPopover().join("|"));
  // A Resume on a quiet thread is checked by reading it again; when those reads fail it says so, and does not stay pending.
  available = false;
  await act(async () => { button("Resume the agents in this thread").props.onPress(); });
  assert.equal(label(), "Resuming…");
  await act(async () => { t.mock.timers.tick(1_600); });
  await act(async () => { t.mock.timers.tick(7_000); });
  assert.equal(label(), "Resuming…");
  await act(async () => { t.mock.timers.tick(53_000); });
  assert.equal(label(), "Not confirmed");
  assert.ok(inPopover().some((line) => line.includes("can't be read here (Ghost Kitchen could not read this thread)")), inPopover().join("|"));
  assert.ok(calls.filter(([name]) => name === "thread.state").length >= 3, "the quiet thread is read again after the control");
});

test("pill: a quiet thread that can't be read says so instead of guessing", async (t) => {
  const now = clock(t);
  const { set, label, open, inPopover } = await pillOf(t, {
    rpc: async (name) => (name === "thread.state" ? { available: false, readAt: Date.now(), reason: "the thread has more than 499 messages" } : { accepted: true }),
  });
  await set(null, now * 1000);
  assert.equal(label(), "Unavailable");
  await open();
  assert.ok(inPopover().includes("This thread's state can't be read here: the thread has more than 499 messages"), inPopover().join("|"));
});

test("pill: a guest sees the state but gets no Pause, Resume or Reply", async (t) => {
  const now = clock(t);
  const { set, open, button, inPopover } = await pillOf(t, { canPost: false });
  await set(meetingThread(now), now * 1000);
  await open();
  assert.equal(button("Pause all agents in this thread"), null);
  assert.equal(button("Reply to Tyr"), null);
  assert.ok(inPopover().includes("Guests can't pause or resume; a member can."));
});

test("pill: incomplete history retries on open, reconnect and while visible, and teardown stops reads", async (t) => {
  const now = clock(t, ["setTimeout"]);
  let turn = 0;
  const { set, label, open, cleanup, button } = await pillOf(t, {
    rpc: async () => {
      turn++;
      return turn === 1 ? { available: false } : { available: true, thread: meetingThread(now, { paused: turn === 2 ? graham : null }) };
    },
  });
  const partial = meetingThread(now, { pauseKnown: false });
  await set(partial, Date.now());
  assert.equal(label(), "Unavailable");
  await open();
  assert.equal(label(), "Paused");
  assert.equal(button("Pause all agents in this thread"), null);
  await act(async () => { t.mock.timers.tick(30_000); });
  assert.equal(label(), "1 for you");
  await set(partial, Date.now(), { status: "stale" });
  const before = turn;
  await set(partial, Date.now());
  assert.ok(turn > before);
  cleanup();
  const stopped = turn;
  await act(async () => { t.mock.timers.tick(90_000); });
  assert.equal(turn, stopped);
});

test("pill: Reply resolves duplicate and missing labels to exactly the asker", async (t) => {
  const now = clock(t);
  const { resolveMentions } = await import("./channels/shared/threads.mjs");
  for (const names of [["Tyr", "Tyr"], [null]]) {
    let inserted;
    globalThis.threadViewComposers = { session: [{ prompt: "Yes", insertText: (text) => { inserted = text; }, focus: async () => {} }] };
    t.after(() => { delete globalThis.threadViewComposers; });
    const { set, open, button } = await pillOf(t, { names });
    await set(meetingThread(now), Date.now());
    await open();
    await act(async () => { button("Reply to Tyr").props.onPress(); });
    const members = names.map((name, i) => ({ name, pubkey: hex(0x10 + i) }));
    assert.deepEqual(resolveMentions("Yes" + inserted, members).mentions.map((m) => m.pubkey), [hex(0x10)]);
  }
});

test("pill: a late RPC from a stopped contribution cannot schedule follow-ups or change its replacement", async (t) => {
  const now = clock(t, ["setTimeout"]);
  const acceptance = Promise.withResolvers();
  const old = await pillOf(t, { rpc: async (name) => name === "thread.control" ? acceptance.promise :
    { available: true, thread: meetingThread(now, { paused: graham }) } });
  await old.set(null, Date.now());
  await old.open();
  await act(async () => { old.button("Resume the agents in this thread").props.onPress(); });
  old.cleanup();
  const count = old.calls.length;
  const replacement = await pillOf(t);
  await replacement.set(meetingThread(now), Date.now());
  await act(async () => { acceptance.resolve({ accepted: true }); });
  await act(async () => { t.mock.timers.tick(61_000); });
  assert.equal(old.calls.length, count);
  assert.equal(replacement.label(), "1 for you");
});

test("pill: a newer direct result expires when the snapshot stops advancing", async (t) => {
  const now = clock(t, ["setTimeout"]);
  let reads = 0;
  const { set, open, button, label } = await pillOf(t, {
    rpc: async (name) => {
      if (name === "thread.control") return { accepted: true };
      if (++reads > 1) return new Promise(() => {});
      return { available: true, thread: meetingThread(now, { paused: graham }) };
    },
  });
  await set(meetingThread(now), Date.now());
  await open();
  await act(() => button("Pause all agents in this thread").props.onPress());
  await act(async () => { button("Pause all agents now").props.onPress(); });
  await act(async () => { t.mock.timers.tick(26_000); });
  assert.equal(label(), "Paused");
  await act(async () => { t.mock.timers.tick(241_000); });
  assert.ok(reads > 1);
  assert.equal(label(), "Unavailable");
  assert.equal(button("Resume the agents in this thread"), null);
});

for (const active of [true, false]) test(`pill: failed Resume reads with ${active ? "a pre-send snapshot" : "no snapshot thread"}`, async (t) => {
  const now = clock(t, ["setTimeout"]);
  let sent = false;
  const { set, open, button, label, inPopover } = await pillOf(t, {
    rpc: async (name) => {
      if (name === "thread.control") { sent = true; return { accepted: true }; }
      if (sent) throw new Error("Offline");
      return { available: true, thread: meetingThread(now, { paused: graham }) };
    },
  });
  await set(active ? meetingThread(now, { paused: graham }) : null, Date.now());
  await open();
  await act(async () => { button("Resume the agents in this thread").props.onPress(); });
  await act(async () => { t.mock.timers.tick(9000); });
  assert.equal(label(), "Resuming…");
  await act(async () => { t.mock.timers.tick(52_000); });
  assert.match(inPopover().join(" "), /can't be read here \(Offline\)/);
  assert.doesNotMatch(inPopover().join(" "), /still shows the pause/);
});

for (const incomplete of [false, true])
for (const late of [false, true]) test(`pill: a ${incomplete ? "partial" : "stale"} feed cannot restore a superseded pause (late RPC: ${late})`, async (t) => {
  const now = clock(t);
  const first = Promise.withResolvers();
  let reads = 0;
  const { set, open, label, button } = await pillOf(t, {
    rpc: () => ++reads === 1 ? first.promise : new Promise(() => {}),
  });
  const complete = () => act(async () => {
    first.resolve({ available: true, marker: { epoch: "a", sequence: 2 }, thread: meetingThread(now, { paused: graham }) });
  });
  await set(null, Date.now());
  if (!late) {
    await complete();
    assert.equal(label(), "Paused");
  }
  const marker = { epoch: "a", sequence: 3 };
  await set(meetingThread(now), Date.now(), { marker });
  assert.equal(label(), "1 for you");
  if (incomplete) await set(meetingThread(now, { pauseKnown: false }), Date.now(), { marker: { epoch: "a", sequence: 4 } });
  else await set(meetingThread(now), Date.now(), { marker, status: "stale" });
  if (late) await complete();
  await open();
  assert.equal(label(), "Loading…");
  assert.equal(button("Resume the agents in this thread"), null);
});

for (const paused of [false, true]) test(`pill: fresh guest role vetoes stale posting permission on reopen (paused: ${paused})`, async (t) => {
  const now = clock(t);
  let role = "member";
  const { set, open, button, inPopover } = await pillOf(t, { role: () => role });
  await set(meetingThread(now, { paused: paused ? graham : null }), Date.now());
  await open();
  const action = paused ? "Resume the agents in this thread" : "Pause all agents in this thread";
  assert.ok(button(action));
  if (!paused) assert.ok(button("Reply to Tyr"));
  role = "guest";
  await open();
  assert.equal(Boolean(button(action)), false);
  assert.equal(Boolean(button("Reply to Tyr")), false);
  assert.match(inPopover().join(" "), /Guests can't pause or resume/);
});

test("pill: reopening during profile loading cannot reuse the old member permission", async (t) => {
  const now = clock(t);
  const profiles = Promise.withResolvers();
  const fresh = Promise.withResolvers();
  let role = "member";
  const { set, open, button, inPopover } = await pillOf(t, {
    role: () => role, members: () => profiles.promise,
  });
  await set(meetingThread(now), Date.now());
  await open();
  role = fresh.promise;
  await open();
  await act(async () => { profiles.resolve({ members: [{ pubkey: owner, name: "Taylor", role: "member" }] }); });
  assert.equal(Boolean(button("Pause all agents in this thread")), false);
  await act(async () => { fresh.resolve("guest"); });
  assert.equal(Boolean(button("Reply to Tyr")), false);
  assert.match(inPopover().join(" "), /Guests can't pause or resume/);
});

test("pill: an authorized viewer retains controls when the mention roster exceeds the profile limit", async (t) => {
  const now = clock(t);
  const { set, open, button } = await pillOf(t, { members: async () => { throw new Error("channel has more than 1000 members"); } });
  await set(meetingThread(now), Date.now());
  await open();
  assert.ok(button("Pause all agents in this thread"));
  assert.ok(button("Reply to Tyr"));
  await set(meetingThread(now, { paused: graham }), Date.now());
  assert.ok(button("Resume the agents in this thread"));
});

test("pill: a late guest profile cannot override the fresh member role after promotion", async (t) => {
  const now = clock(t);
  const profiles = Promise.withResolvers();
  let role = "guest";
  const { set, open, button, inPopover } = await pillOf(t, {
    role: () => role, members: () => profiles.promise,
  });
  await set(meetingThread(now), Date.now());
  await open();
  assert.equal(Boolean(button("Reply to Tyr")), false);
  role = "member";
  await open();
  assert.ok(button("Reply to Tyr"));
  await act(async () => { profiles.resolve({ members: [{ pubkey: owner, name: "Taylor", role: "guest" }] }); });
  assert.ok(button("Pause all agents in this thread"));
  assert.ok(button("Reply to Tyr"));
  assert.doesNotMatch(inPopover().join(" "), /Guests can't pause or resume/);
});

for (const viewer of [owner, sam]) test(`pill: sharing copy for ${viewer === owner ? "owner" : "teammate"} follows each agent's evidence`, async (t) => {
  const now = clock(t);
  const { set, open, inPopover } = await pillOf(t, { viewer });
  const [agent] = meetingThread(now).agents;
  await set(meetingThread(now, { agents: [
    { ...agent, state: "private", source: null },
    { ...agent, name: "Unknown", pubkey: hex(17), state: "unknown" },
    { ...agent, name: "Public", pubkey: hex(18) },
  ] }), now * 1000);
  await open();
  const lines = inPopover();
  assert.ok(lines.includes(viewer === owner ? "Your agent shares no progress summaries." : "Taylor keeps activity private. Only replies are shared."));
  assert.ok(lines.includes("Progress sharing is unknown."));
  assert.ok(lines.includes(viewer === owner ? "Your agent shares progress summaries with teammates." : "Taylor shares progress summaries. Tool calls stay private."));
  assert.doesNotMatch(lines.join(" "), /you see (its )?tool calls/i);
});

for (const count of [9, 16]) test(`pill: all ${count} questions visible, only members can reply to every asker`, async (t) => {
  const now = clock(t);
  const { resolveMentions } = await import("./channels/shared/threads.mjs");
  const [agent] = meetingThread(now).agents;
  const agents = Array.from({ length: count }, (_, i) => ({
    ...agent, name: `Helper${i}`, pubkey: hex(0x10 + i), at: now - i, text: `Question ${i}?`,
  }));
  const thread = meetingThread(now, { agents });
  let inserted;
  globalThis.threadViewComposers = { session: [{ prompt: "", insertText: (text) => { inserted = text; }, focus: async () => {} }] };
  t.after(() => { delete globalThis.threadViewComposers; });
  for (const role of ["member", "guest"]) {
    const { set, open, label, button, inPopover } = await pillOf(t, { names: agents.map(a => a.name), role: () => role });
    await set(thread, now * 1000);
    assert.equal(label(), `${count} for you`);
    await open();
    const lines = inPopover();
    for (const asker of agents) {
      assert.ok(lines.includes(asker.text));
      assert.equal(Boolean(button(`Reply to ${asker.name}`)), role === "member");
    }
    if (role === "member") {
      const last = agents.at(-1);
      await act(async () => { button(`Reply to ${last.name}`).props.onPress(); });
      assert.deepEqual(resolveMentions(inserted, agents).mentions.map(m => m.pubkey), [last.pubkey]);
    }
  }
});

// Synthetic copies of #455 docs/orderup at d3ea733e21fd3f0352a4006936cd8e0b0973fe07.
const fixture = async (name) => JSON.parse(await readFile(new URL(`./test-fixtures/orderup/${name}.json`, import.meta.url)));
const joinCase = await fixture("child-join");
const decision = await fixture("decision");
const peer = await fixture("peer-waiting");
const { linkedGoals, goalReads } = load(output);

function projection() {
  const snapshots = [decision, joinCase.secondSnapshot];
  const bindings = joinCase.bindings.map((b) => {
    const { runId, revision } = snapshots.find((s) => s.handoffId === b.handoffId);
    return { ...b, runId, revision, attempt: 1 };
  });
  bindings[0].decisionId = decision.decision.id;
  bindings[0].openOrigin = "https://example.invalid";
  bindings[0].recheckAndOpen = () => {};
  return { viewer: joinCase.viewer, parentId: joinCase.parentId, channel, root: joinCase.root,
    epoch: "a", generation: 0, bindings: bindings.reverse(), snapshots };
}

test("linked goals require an unambiguous current grant and exact immutable binding", () => {
  const read = projection();
  const activity = { status: "live", refreshedAt: 1000, marker: { epoch: "a" }, viewer: read.viewer, channels: [{ channel, canPost: true }] };
  const select = (changes = {}, feed = {}, first = decision) => linkedGoals(read.parentId, joinCase,
    { ...activity, ...feed }, { ...read, snapshots: [first], ...changes }, 1);
  const [goal] = select();
  assert.equal(goal.question, decision.decision.question);
  assert.equal(goal.open, read.bindings[1].recheckAndOpen);
  for (const change of [{ viewer: sam }, { parentId: "other" }, { root }, { channel: otherChannel },
    { bindings: [] }, { bindings: [...read.bindings, read.bindings[1]] }, { snapshots: [decision, decision] }]) {
    assert.deepEqual(select(change), []);
  }
  for (const feed of [{ viewer: null }, { channels: [] }, { status: "stale" }, { refreshedAt: -999999 },
    { marker: { epoch: "reconnect" } }]) assert.deepEqual(select({}, feed), []);
  for (const change of [{ version: 2 }, { revision: 3 }, { runId: joinCase.secondSnapshot.runId },
    { runId: null }, { handoffId: root }, { channel: otherChannel }, { root }, { allowedActions: [] }]) {
    assert.deepEqual(select({}, {}, { ...decision, ...change }), []);
  }
  for (const question of [" ", "a\nb", "a\u0000", "<b>ask</b>", "x".repeat(281)]) {
    const [safe] = select({}, {}, { ...decision, decision: { ...decision.decision, question } });
    assert.equal(safe.question, null);
    assert.ok(safe.open);
  }
  for (const runLink of [decision.runLink + "?x", decision.runLink.replace("https", "http"), "https://other.invalid/runs/" + decision.runId]) {
    assert.equal(select({}, {}, { ...decision, runLink })[0].open, null);
  }
  const guestRows = select({}, { channels: [{ channel, canPost: false }] });
  assert.deepEqual(guestRows, []);
  assert.equal(guestRows[0]?.question ?? null, null);
  assert.equal(guestRows[0]?.open ?? null, null);
  const stripped = { ...read, bindings: read.bindings.map(({ childId, handoffId, runId, revision }) =>
    ({ childId, handoffId, runId, revision })) };
  const [revoked] = select({ bindings: stripped.bindings });
  assert.equal(revoked.question, null);
  assert.equal(revoked.open, null);
  assert.equal(select({}, {}, { ...decision, decision: { ...decision.decision, assignee: sam } })[0].question, null);
});

test("open roster replaces grants at equal revision, drops old epoch and prioritizes my decision", async (t) => {
  const now = clock(t);
  const read = projection();
  read.parentId = "session";
  read.root = root;
  read.snapshots = read.snapshots.map((s) => ({ ...s, root }));
  let role = "member";
  const { set, open, label, inPopover, calls } = await pillOf(t, { viewer: read.viewer, useRead: () => read, role: () => role });
  const refresh = (epoch = "a") => set(meetingThread(now), now * 1000, { marker: { epoch, sequence: 1 } });
  await refresh();
  await open();
  assert.match(label(), /^Your decision/);
  const text = () => inPopover().join(" ");
  assert.match(text(), /Your decision.*Schedule pending.*Open run.*Notes ready/);
  role = "guest";
  await open();
  assert.doesNotMatch(text(), /Your decision|Should the sample|Open run|Prepare a sample release|Notes ready/);
  assert.doesNotMatch(label(), /Your decision/);
  role = "member";
  await open();
  assert.doesNotMatch(text(), /Your decision/);
  read.generation++;
  await refresh();
  assert.match(text(), /Your decision/);
  read.snapshots[0] = { ...peer, root };
  await refresh();
  assert.doesNotMatch(text(), /Your decision|Should the sample|Open run/);
  assert.match(text(), /Schedule pending/);
  await refresh("b");
  assert.doesNotMatch(text(), /Notes ready|Schedule pending/);
  read.epoch = "b";
  await refresh("b");
  assert.match(text(), /Notes ready/);
  assert.ok(!calls.some(([name]) => name === "thread.control"));
});

test("a decision notification opens its session and highlights only that current decision until it resolves", async (t) => {
  const now = clock(t);
  const { openNotification, focusDecision } = load(output);
  t.after(() => focusDecision(null));
  const read = projection();
  read.parentId = "session";
  read.root = root;
  read.snapshots = read.snapshots.map((s) => ({ ...s, root }));
  const { set, open, label, inPopover } = await pillOf(t, { viewer: read.viewer, useRead: () => read });
  const refresh = () => set(meetingThread(now), now * 1000, { marker: { epoch: "a", sequence: 1 } });
  await refresh();
  await open();
  assert.doesNotMatch(inPopover().join(" "), /from your notification/);
  // A notice for an older decision of the same run highlights nothing.
  const opened = [], screens = [];
  const tap = (data) => openNotification({ event: { type: "opened", notificationId: "n", data },
    navigation: { openAgent: (input) => opened.push(input.agentId) }, openScreen: (input) => screens.push(input.screenId) });
  await act(async () => tap({ kind: "buzz-decision", parentId: "session", runId: decision.runId, decisionId: "window-0" }));
  assert.doesNotMatch(inPopover().join(" "), /from your notification/);
  await act(async () => tap({ kind: "buzz-decision", parentId: "session", runId: decision.runId, decisionId: decision.decision.id }));
  assert.deepEqual(opened, ["session", "session"]);
  const text = () => inPopover().join(" ");
  assert.match(text(), /Your decision · Waiting.*from your notification.*Should the sample/);
  assert.match(label(), /^Your decision/);
  // Resolution at a newer revision clears the decision and its highlight.
  read.snapshots[0] = { ...decision, root, revision: 5, state: "running", decision: null, blocker: null };
  read.bindings = read.bindings.map((b) => b.handoffId === decision.handoffId ? { ...b, revision: 5, decisionId: undefined } : b);
  await refresh();
  assert.doesNotMatch(text(), /from your notification|Your decision|Should the sample/);
  assert.match(text(), /Linked run · Running/);
  // Other Buzz notices keep their own targets; a notice without one falls back to Paseo's.
  tap({ kind: "buzz-screen", screenId: "inbox" });
  tap({ kind: "buzz-agent", agentId: "parent" });
  assert.deepEqual(screens, ["inbox"]);
  assert.deepEqual(opened.slice(2), ["parent"]);
  assert.throws(() => tap(undefined), /No Buzz notification target/);
  assert.throws(() => tap({ kind: "buzz-screen", screenId: "elsewhere" }), /No Buzz notification target/);
});

test("the goal card is legible to screen readers with one stop for its summary and one for Open run", async (t) => {
  const now = clock(t);
  const read = projection();
  read.parentId = "session";
  read.root = root;
  read.snapshots = read.snapshots.map((s) => ({ ...s, root }));
  const { set, open, popover } = await pillOf(t, { viewer: read.viewer, useRead: () => read });
  await set(meetingThread(now), now * 1000, { marker: { epoch: "a", sequence: 1 } });
  await open();
  const { goalSummary } = load(output);
  const [mine, other] = popover().root.findAll((n) => typeof n.type === "string" && n.props.accessible === true &&
    /^(Your decision|Linked run)\./.test(n.props.accessibilityLabel ?? ""));
  assert.match(mine.props.accessibilityLabel, /^Your decision\. Prepare a sample release\. Question: .*Status: Waiting/);
  assert.match(other.props.accessibilityLabel, /^Linked run\./);
  // The link is its own stop, named for its run, and its visible text is not read twice.
  const links = popover().root.findAll((n) => typeof n.type === "string" && n.props.testID === "buzz-linked-goal-open");
  assert.equal(links.length, 1);
  assert.equal(links[0].props.accessibilityRole, "link");
  assert.equal(links[0].props.accessibilityLabel, "Open run: " + decision.goal);
  assert.equal(links[0].findByType("Text").props.accessible, false);
  assert.ok(!mine.findAll((n) => n.props.testID === "buzz-linked-goal-open").length);
  const summary = goalSummary({ mine: true, focused: false, state: "waiting", goal: decision.goal, question: decision.decision.question,
    step: decision.step, blocker: decision.blocker, outcome: null, updatedAt: decision.updatedAt });
  assert.match(summary, /^Your decision\. Prepare a sample release\. Question: Should the sample.*Status: Waiting\. Step: Choose a release window\. Blocked: Schedule pending\. Updated /);
  assert.match(goalSummary({ mine: false, state: "succeeded", goal: "g", question: null, step: "merged", blocker: null, outcome: "Released", updatedAt: "bad" }),
    /^Linked run\. g\. Status: Done\. Step: merged\. Outcome: Released$/);
});

for (const compact of [true, false]) test((compact ? "phone: " : "desktop: ") + "registered handoff cards and pill share retry, revocation and late-read handling across tab changes", async (t) => {
  const now = clock(t, ["setTimeout"]);
  const read = projection();
  read.bindings.reverse(); // Fixture order is opposite the cards.
  const opened = [], requests = [];
  let answer = read;
  globalThis.threadViewAgents[read.parentId] = { provider: "buzz-threads", metadata: {
    "buzz-channels.channel": channel, "buzz-channels.thread": link(channel, read.root) } };
  const subscribe = () => () => {};
  globalThis.goalPaseo = { agents: { ref: (id) => ({ subscribe, timeline: { subscribe, refetch: async () => ({
    agent: { id, labels: { "paseo.parent-agent-id": read.parentId } }, entries: [], epoch: "a" }) } }) } };
  const { begin, useRead } = goalReads(async (input) => {
    requests.push(input);
    if (answer instanceof Error) throw answer;
    return answer;
  }, (url) => opened.push(url));
  let resolveRole;
  const pending = new Promise((resolve) => { resolveRole = resolve; });
  const pill = await pillOf(t, { compact, viewer: read.viewer, agentId: read.parentId, role: () => pending, useRead });
  await pill.set({ ...meetingThread(now), root: read.root }, now * 1000);
  const { Component } = pill.renderers.get("buzz-handoff");
  const card = (item, agentId = read.parentId) => React.createElement(Component, { item, layout: { compact, platform: compact ? "ios" : "web" }, agentId, theme: { colors: light } });
  let views;
  await act(async () => { views = joinCase.cards.map((item) => create(card(item))); });
  t.after(() => {
    act(() => views.forEach((v) => v.unmount()));
    delete globalThis.goalPaseo;
    delete globalThis.threadViewAgents[read.parentId];
  });
  await act(async () => t.mock.timers.tick(1500));
  const [b, a] = views;
  assert.match(texts(a).join(" "), /Sample release/);
  assert.doesNotMatch(texts(a).join(" "), /Schedule pending/);
  await act(async () => begin()(read));
  assert.match(texts(b).join(" "), /Notes ready/);
  assert.doesNotMatch(texts(b).join(" "), /Open run|Should the sample/);
  assert.ok(texts(a).includes(decision.decision.question));
  assert.doesNotMatch(texts(a).join(" "), /Notes ready/);
  const press = a.root.findByProps({ testID: "buzz-linked-goal-open" }).props.onPress;
  await act(press);
  assert.deepEqual(opened, [decision.runLink]);
  assert.deepEqual(requests, [{ parentId: read.parentId, channel, root: read.root, generation: 0 }]);
  answer = { ...read, bindings: [{ ...read.bindings[0], openOrigin: undefined, decisionId: undefined }, read.bindings[1]] };
  await act(a.root.findByProps({ testID: "buzz-linked-goal-open" }).props.onPress);
  assert.deepEqual(opened, [decision.runLink]);
  assert.doesNotMatch(texts(a).join(" "), /Should the sample|Open run/);
  assert.doesNotMatch(pill.label(), /Your decision/);
  await act(async () => begin()(read));
  assert.equal(pill.label(), "Your decision");
  const oldEpoch = Promise.withResolvers();
  answer = oldEpoch.promise;
  let oldOpen;
  await act(async () => { oldOpen = a.root.findByProps({ testID: "buzz-linked-goal-open" }).props.onPress(); });
  await act(async () => {
    pill.subscriptions.get("channels.activity")({ status: "live", viewer: read.viewer, refreshedAt: now * 1000,
      marker: { epoch: "b", sequence: 2 }, channels: [{ channel, canPost: true, threads: [] }] });
    oldEpoch.resolve(read);
    await oldOpen;
  });
  assert.deepEqual(opened, [decision.runLink]);
  assert.doesNotMatch(pill.label(), /Your decision/);
  await pill.set({ ...meetingThread(now), root: read.root }, now * 1000);
  await act(async () => begin()(read));
  answer = new Error("read failed");
  await act(a.root.findByProps({ testID: "buzz-linked-goal-open" }).props.onPress);
  assert.doesNotMatch(texts(a).join(" "), /Should the sample|Open run|Schedule pending/);
  assert.doesNotMatch(pill.label(), /Your decision/);
  await act(async () => begin()(read));
  await act(async () => a.update(card(joinCase.cards[1], "elsewhere")));
  assert.doesNotMatch(texts(a).join(" "), /Open run|Should the sample|Schedule pending/);
  await act(async () => a.update(card(joinCase.cards[1])));
  await act(async () => t.mock.timers.tick(1500));
  assert.ok(texts(a).includes(decision.decision.question));
  assert.equal(pill.label(), "Your decision");
  const original = a.root.findByProps({ testID: "buzz-handoff-card" });
  const callsBeforeRetry = pill.calls.slice();
  const delayed = begin();
  const retry = {
    ...read,
    bindings: [{ ...read.bindings[0], attempt: 2, revision: 5, decisionId: undefined }, read.bindings[1]],
    snapshots: [{ ...read.snapshots[0], state: "running", revision: 5, step: "Second attempt",
      decision: null, blocker: null, allowedActions: ["status"] }, read.snapshots[1]],
  };
  await act(async () => begin()(retry));
  await act(async () => delayed(read));
  assert.equal(a.root.findByProps({ testID: "buzz-handoff-card" }), original);
  assert.equal(a.root.findAllByProps({ testID: "buzz-linked-goal" }).length, 1);
  assert.match(texts(a).join(" "), /Second attempt/);
  assert.doesNotMatch(texts(a).join(" "), /Should the sample|Open run/);
  assert.doesNotMatch(pill.label(), /Your decision/);
  assert.deepEqual([...pill.subscriptions.keys()].sort(), ["channels.activity", "inbox.items"]);
  assert.deepEqual(pill.calls, callsBeforeRetry);
  // An old attempt cannot restore a retired decision even with a higher revision.
  await act(async () => begin()({ ...read,
    bindings: [{ ...read.bindings[0], revision: 9 }, read.bindings[1]],
    snapshots: [{ ...read.snapshots[0], revision: 9 }, read.snapshots[1]],
  }));
  assert.doesNotMatch(pill.label(), /Your decision/);
  assert.doesNotMatch(texts(a).join(" "), /Should the sample|Open run/);
  const reused = { ...retry,
    bindings: [{ ...retry.bindings[0], revision: 6, decisionId: decision.decision.id }, read.bindings[1]],
    snapshots: [{ ...read.snapshots[0], revision: 6 }, read.snapshots[1]],
  };
  await act(async () => begin()(reused));
  assert.match(texts(a).join(" "), /Schedule pending/);
  assert.doesNotMatch(texts(a).join(" "), /Should the sample/);
  assert.doesNotMatch(pill.label(), /Your decision/);
  const next = { ...retry,
    bindings: [{ ...retry.bindings[0], revision: 7, decisionId: "next" }, read.bindings[1]],
    snapshots: [{ ...read.snapshots[0], revision: 7, decision: { ...decision.decision, id: "next" } }, read.snapshots[1]],
  };
  await act(async () => begin()(next));
  assert.equal(pill.label(), "Your decision");
  const pendingRead = begin();
  await act(async () => begin()({ ...next, bindings: [] }));
  assert.doesNotMatch(pill.label(), /Your decision/);
  assert.doesNotMatch(texts(a).join(" "), /Should the sample|Open run|Schedule pending/);
  await act(async () => begin()(null));
  await act(async () => pendingRead(next));
  assert.doesNotMatch(pill.label(), /Your decision/);
  assert.doesNotMatch(texts(a).join(" "), /Should the sample|Open run|Schedule pending/);
  assert.match(texts(a).join(" "), /Sample release/);
  await act(async () => begin()(next));
  const recheck = Promise.withResolvers();
  answer = recheck.promise;
  let opening;
  await act(async () => { opening = a.root.findByProps({ testID: "buzz-linked-goal-open" }).props.onPress(); });
  await pill.open();
  assert.doesNotMatch(pill.inPopover().join(" "), /Your decision|Should the sample|Open run/);
  await pill.dismiss();
  assert.equal(pill.label(), "Your decision");
  await act(async () => resolveRole("guest"));
  await act(async () => { recheck.resolve(next); await opening; });
  await act(press);
  assert.deepEqual(opened, [decision.runLink]);
  assert.doesNotMatch(pill.label(), /Your decision/);
  assert.doesNotMatch(texts(a).join(" "), /Open run|Should the sample|Schedule pending/);
});

test("a dismissed role check cannot revoke a newer member read", async (t) => {
  const now = clock(t);
  const read = projection();
  const older = Promise.withResolvers();
  let role = older.promise;
  globalThis.threadViewAgents[read.parentId] = { provider: "buzz-threads", metadata: {
    "buzz-channels.channel": channel, "buzz-channels.thread": link(channel, read.root) } };
  t.after(() => { delete globalThis.threadViewAgents[read.parentId]; });
  const pill = await pillOf(t, { viewer: read.viewer, agentId: read.parentId, role: () => role, useRead: () => read });
  await pill.set({ ...meetingThread(now), root: read.root }, now * 1000);
  await pill.open();
  role = "member";
  await pill.open();
  await act(async () => older.resolve("guest"));
  assert.equal(pill.label(), "Your decision");
  assert.ok(pill.inPopover().includes(decision.decision.question));
});

test("assignment pins the run across lagging pending and replacement reads", () => {
  const read = projection();
  const { begin } = goalReads(async () => null, assert.fail);
  const change = (runId, revision, state, attempt = 1) => ({
    ...read, bindings: [{ ...read.bindings[1], runId, revision, attempt }],
    snapshots: [{ ...decision, runId, revision, state }],
  });
  const pending = change(null, 1, "pending");
  assert.equal(begin()(pending).bindings.length, 1);
  assert.equal(begin()(read).bindings.length, 2);
  assert.deepEqual(begin()(pending).bindings, []);
  assert.deepEqual(begin()(change(null, 5, "pending")).bindings, []);
  assert.deepEqual(begin()(change(channel, 5, "waiting", 2)).bindings, []);
});

for (const synthetic of [false, true]) test(synthetic ? "shared activity refresh with a synthetic reader" :
  "default registration uses only the exported linkedRuns contract", async (t) => {
  const now = clock(t, ["setTimeout"]);
  const { contracts } = load(output);
  const { parentId, root, viewer } = joinCase;
  const input = { parentId, channel, root, generation: 0 };
  const binding = { ...joinCase.bindings[0], attempt: 1, revision: decision.revision, runId: decision.runId, openOrigin: "https://example.invalid" };
  const row = { ...decision, decision: null, blocker: null };
  const read = { ...input, epoch: "a", viewer, bindings: [binding], snapshots: [row] };
  let answer = read;
  globalThis.openedRuns = [];
  globalThis.threadViewAgents[parentId] = { provider: "buzz-threads", metadata: {
    "buzz-channels.channel": channel, "buzz-channels.thread": link(channel, root) } };
  const subscribe = () => () => {};
  globalThis.goalPaseo = { agents: { ref: (id) => ({ subscribe, timeline: { subscribe, refetch: async () => ({
    agent: { id, labels: { "paseo.parent-agent-id": parentId } }, entries: [], epoch: "a" }) } }) } };
  const requests = [];
  const fetchRead = async (args) => {
    requests.push(args);
    assert.deepEqual(args, input);
    if (answer instanceof Error) throw answer;
    return answer;
  };
  const pill = await pillOf(t, { registered: !synthetic, viewer, agentId: parentId,
    useRead: synthetic ? load(output).sharedReads(fetchRead) : undefined,
    rpc: async (name, args) => name === contracts.linkedRuns?.name ? fetchRead(args) : {},
  });
  const refresh = () => pill.set({ ...meetingThread(now), root }, now * 1000);
  await refresh();
  let view;
  await act(async () => { view = create(React.createElement(pill.renderers.get("buzz-handoff").Component,
    { item: joinCase.cards[1], agentId: parentId, theme: { colors: light } })); });
  t.after(() => {
    act(() => view.unmount());
    delete globalThis.goalPaseo;
    delete globalThis.openedRuns;
    delete globalThis.threadViewAgents[parentId];
  });
  await act(async () => t.mock.timers.tick(1500));
  await pill.open();
  const card = () => texts(view).join(" ");
  const roster = () => pill.inPopover().join(" ");
  assert.match(card(), /Sample release/);
  if (!synthetic && !contracts.linkedRuns) {
    assert.deepEqual(requests, []);
    assert.doesNotMatch(card() + roster(), /Open run|Choose a release window/);
    return;
  }
  assert.deepEqual(requests, [input]);
  const original = view.root.findByProps({ testID: "buzz-handoff-card" });
  for (const text of [card, roster]) assert.match(text(), /Choose a release window/);
  const press = () => view.root.findByProps({ testID: "buzz-linked-goal-open" }).props.onPress();
  const delayed = Promise.withResolvers();
  answer = delayed.promise;
  await refresh();
  const tap = view.root.findByProps({ testID: "buzz-linked-goal-open" }).props.onPress;
  let pending;
  await act(async () => { pending = tap(); tap(); });
  assert.equal(requests.length, 2);
  const checking = () => {
    assert.equal(view.root.findByProps({ accessibilityLabel: "Checking run access" }).props.disabled, true);
    for (const text of [card, roster]) assert.match(text(), /Checking…/);
  };
  checking();
  const authorization = Promise.withResolvers();
  answer = authorization.promise;
  await act(async () => delayed.resolve(read));
  checking();
  assert.equal(requests.length, 3);
  assert.deepEqual(globalThis.openedRuns, []);
  await act(async () => { authorization.resolve(read); await pending; });
  assert.deepEqual(globalThis.openedRuns, [row.runLink]);
  assert.doesNotMatch(card() + roster(), /Checking…/);

  // The tap starts first. Keep both surfaces busy while a newer refresh
  // arrives and do not replace that refresh with the older check response.
  const lateCheck = Promise.withResolvers();
  answer = lateCheck.promise;
  await act(async () => { pending = press(); });
  answer = { ...read, snapshots: [{ ...row, step: "Window confirmed" }] };
  await refresh();
  checking();
  await act(async () => { lateCheck.resolve(read); await pending; });
  assert.deepEqual(globalThis.openedRuns, [row.runLink, row.runLink]);
  for (const text of [card, roster]) assert.match(text(), /Window confirmed/);
  assert.equal(requests.length, 5);
  globalThis.openedRuns.length = 0;

  const withdrawal = Promise.withResolvers();
  answer = withdrawal.promise;
  await refresh();
  await act(async () => { pending = press(); });
  checking();
  await act(async () => { withdrawal.resolve(null); await pending; });
  assert.equal(requests.length, 6);
  assert.deepEqual(globalThis.openedRuns, []);
  assert.doesNotMatch(card() + roster(), /Checking…|Open run/);
  answer = read;
  await refresh();
  answer = { ...read, bindings: [{ ...binding, openOrigin: undefined }] };
  await act(press);
  assert.deepEqual(globalThis.openedRuns, []);
  assert.doesNotMatch(card() + roster(), /Open run/);
  const late = Promise.withResolvers();
  answer = late.promise;
  await refresh();
  answer = { ...read, bindings: [{ ...binding, attempt: 2, revision: 5 }],
    snapshots: [{ ...row, revision: 5, state: "running", step: "Second attempt" }] };
  await refresh();
  await act(async () => late.resolve(read));
  assert.equal(view.root.findByProps({ testID: "buzz-handoff-card" }), original);
  for (const text of [card, roster]) assert.match(text(), /Second attempt/);
  for (const denied of [null, new Error("unavailable")]) {
    const retry = answer;
    answer = denied;
    await refresh();
    assert.doesNotMatch(card() + roster(), /Second attempt|Open run|Choose a release window/);
    assert.match(card(), /Sample release/);
    answer = retry;
    await refresh();
    assert.match(card(), /Second attempt/);
  }

  // The roster keeps the stream alive when the originating card disappears.
  const latestRead = answer;
  const abandoned = Promise.withResolvers();
  answer = abandoned.promise;
  await refresh();
  const before = requests.length;
  await act(async () => { pending = press(); });
  await act(async () => view.unmount());
  await act(async () => { abandoned.resolve(latestRead); await pending; });
  assert.equal(requests.length, before);
  assert.deepEqual(globalThis.openedRuns, []);
});

test("a tap during activity refresh rechecks once after an identical grant", async () => {
  const read = projection();
  let checks = 0;
  const opened = [];
  const stream = goalReads(async () => { checks++; return read; }, (url) => opened.push(url));
  const initial = stream.begin()(read);
  const refresh = stream.begin();
  const tap = initial.bindings.find((b) => b.openOrigin).recheckAndOpen;
  const first = tap(() => true);
  const repeat = tap(() => true);
  assert.equal(checks, 0);
  refresh(read);
  await Promise.all([first, repeat]);
  assert.deepEqual({ checks, opened }, { checks: 1, opened: [decision.runLink] });
});

test("a deferred tap cannot follow a replacement binding, stale scope or failed authorization", async () => {
  const read = projection();
  const grant = read.bindings.find((b) => b.openOrigin);
  const replace = (patch) => ({ ...read, bindings: [{ ...grant, ...patch }] });
  for (const changed of [null, { ...read, viewer: sam }, { ...read, parentId: "another" },
    { ...read, root: hex(88) }, { ...read, epoch: "new" }, { ...read, generation: 1 },
    replace({ openOrigin: undefined }), replace({ childId: "other" }),
    { ...replace({ revision: 5, attempt: 2 }), snapshots: [{ ...decision, revision: 5 }] }]) {
    let checks = 0;
    const stream = goalReads(async () => { checks++; return read; }, assert.fail);
    const initial = stream.begin()(read);
    const finish = stream.begin();
    const tap = initial.bindings.find((b) => b.openOrigin).recheckAndOpen(() => true);
    finish(changed);
    await tap;
    assert.equal(checks, 0);
  }
  for (const result of [null, new Error("unavailable"), replace({ openOrigin: undefined }),
    { ...read, viewer: sam }, { ...replace({ revision: 5 }), snapshots: [{ ...decision, revision: 5 }] }]) {
    const stream = goalReads(async () => {
      if (result instanceof Error) throw result;
      return result;
    }, assert.fail);
    const initial = stream.begin()(read);
    const finish = stream.begin();
    const tap = initial.bindings.find((b) => b.openOrigin).recheckAndOpen(() => true);
    finish(read);
    await tap;
    assert.ok(!stream.get()?.checking);
  }
});

for (const first of ["authorization", "refresh"]) test("refresh during Open preserves one tap when " + first + " finishes first", async () => {
  const read = projection();
  const auth = Promise.withResolvers();
  let checks = 0;
  const opened = [];
  const stream = goalReads(async () => { checks++; return auth.promise; }, (url) => opened.push(url));
  const initial = stream.begin()(read);
  const tap = initial.bindings.find((b) => b.openOrigin).recheckAndOpen;
  const pending = tap(() => true);
  const refresh = stream.begin();
  if (first === "authorization") {
    auth.resolve(read);
    await new Promise((resolve) => setImmediate(resolve));
  } else refresh(read);
  assert.deepEqual(opened, []);
  assert.equal(stream.get().checking, true);
  const repeat = stream.get().bindings.find((b) => b.openOrigin).recheckAndOpen(() => true);
  if (first === "authorization") refresh(read);
  else auth.resolve(read);
  await Promise.all([pending, repeat]);
  assert.equal(checks, 1);
  assert.deepEqual(opened, [decision.runLink]);
  assert.equal(stream.get().checking, false);
});

for (const reset of ["remount", "permission generation"]) test("ordering survives " + reset, async (t) => {
  const now = clock(t);
  const read = projection();
  const grant = read.bindings.find((b) => b.openOrigin);
  read.bindings = [grant];
  read.snapshots = [decision];
  const route = { channel, root: read.root };
  let answer = read;
  const useRead = load(output).sharedReads(async ({ generation }) => ({ ...answer, generation }));
  const host = await pillOf(t, { registered: true, viewer: read.viewer, agentId: "native" });
  const refresh = (viewer = read.viewer) => host.set(null, now * 1000, { viewer });
  await refresh();
  let current;
  function Probe({ generation }) {
    current = useRead(read.parentId, generation, route);
    return null;
  }
  const probe = (generation) => React.createElement(Probe, { generation });
  let view;
  await act(async () => { view = create(probe(0)); });
  t.after(() => act(() => view.unmount()));
  assert.equal(current.bindings.find((b) => b.openOrigin).decisionId, decision.decision.id);
  const next = { ...read, bindings: [{ ...grant, attempt: 2, revision: 5, decisionId: undefined }],
    snapshots: [{ ...decision, state: "running", revision: 5, decision: null }] };
  answer = next;
  await refresh();
  assert.equal(current.bindings[0].attempt, 2);
  answer = read;
  if (reset === "remount") {
    await act(async () => view.unmount());
    await act(async () => { view = create(probe(0)); });
  } else {
    await act(async () => useRead.revoke(channel));
    await act(async () => view.update(probe(1)));
    assert.equal(current, null);
    await refresh();
  }
  assert.deepEqual(current.bindings.map((b) => b.attempt), [], "reject lagging attempts");
  answer = { ...read, bindings: [{ ...grant, revision: 9 }], snapshots: [{ ...decision, revision: 9 }] };
  await refresh();
  assert.equal(current.bindings.length, 0, "a higher revision cannot resurrect attempt one");
  answer = { ...read, bindings: [{ ...grant, attempt: 2, revision: 6 }],
    snapshots: [{ ...decision, revision: 6 }] };
  await refresh();
  assert.equal(current.bindings[0].decisionId, undefined, "a retired decision stays retired");
  await refresh(sam);
  assert.equal(current, null, "never reuse another viewer's read");
  answer = { ...read, viewer: sam, bindings: [{ ...grant, openOrigin: undefined, decisionId: undefined }],
    snapshots: [{ ...decision, decision: null, runLink: null, allowedActions: ["status"] }] };
  await refresh(sam);
  assert.equal(current.bindings[0].attempt, 1);
  assert.equal(current.bindings[0].openOrigin, undefined);
  assert.equal(current.bindings[0].decisionId, undefined);
});

test("overlapping refresh and Open require both reads and a mounted route", async () => {
  const read = projection();
  const denied = { ...read, bindings: [] };
  const newer = { ...read, bindings: read.bindings.map((b) => ({ ...b, revision: b.revision + 1 })),
    snapshots: read.snapshots.map((s) => ({ ...s, revision: s.revision + 1 })) };
  for (const [authorization, activity, mounted] of [
    [null, read, true], [denied, read, true], [new Error("failed"), read, true],
    [read, null, true], [read, newer, true], [read, { ...read, viewer: sam }, true],
    [read, { ...read, root: hex(99) }, true], [read, denied, true], [read, read, false],
  ]) {
    const auth = Promise.withResolvers();
    const stream = goalReads(() => auth.promise, assert.fail);
    const initial = stream.begin()(read);
    let active = true;
    const pending = initial.bindings.find((b) => b.openOrigin).recheckAndOpen(() => active);
    const refresh = stream.begin();
    active = mounted;
    refresh(activity);
    if (authorization instanceof Error) auth.reject(authorization);
    else auth.resolve(authorization);
    await pending;
    assert.ok(!stream.get()?.checking);
  }
});

test("reconnect cannot change state at equal revision or reopen a terminal attempt", () => {
  const read = projection();
  const history = load(output).goalHistory();
  const accept = (state, revision, attempt = 1) => {
    const stream = goalReads(assert.fail, assert.fail, history);
    return stream.begin()({ ...read, bindings: [{ ...read.bindings[1], revision, attempt }],
      snapshots: [{ ...decision, state, revision, decision: null }] }).bindings.length;
  };
  assert.equal(accept("running", 3), 1);
  assert.equal(accept("waiting", 3), 0);
  assert.equal(accept("failed", 4), 1);
  assert.equal(accept("running", 5), 0);
  assert.equal(accept("running", 5, 2), 1);
});

for (const compact of [true, false]) test((compact ? "phone: " : "desktop: ") + "a peer's local handoff card and roster agree across reconnect and completion", async (t) => {
  const now = clock(t, ["setTimeout"]);
  const read = projection();
  const parentId = "peer-session";
  const childId = "peer-child";
  const binding = { childId, handoffId: peer.handoffId, runId: peer.runId, revision: peer.revision, attempt: 1 };
  Object.assign(read, { parentId, viewer: sam, bindings: [binding], snapshots: [peer] });
  globalThis.threadViewAgents[parentId] = { provider: "buzz-threads", metadata: {
    "buzz-channels.channel": channel, "buzz-channels.thread": link(channel, read.root) } };
  const subscribe = () => () => {};
  globalThis.goalPaseo = { agents: { ref: (id) => ({ subscribe, timeline: { subscribe, refetch: async () => ({
    agent: { id, labels: { "paseo.parent-agent-id": parentId } }, entries: [], epoch: "a" }) } }) } };
  const { begin, useRead } = goalReads(assert.fail, assert.fail);
  const pill = await pillOf(t, { compact, viewer: sam, agentId: parentId, useRead });
  const connect = (epoch) => pill.set({ ...meetingThread(now), root: read.root }, now * 1000, { marker: { epoch, sequence: 1 } });
  await connect("a");
  const { Component } = pill.renderers.get("buzz-handoff");
  const item = structuredClone(joinCase.cards[1]);
  item.data.childId = childId;
  let card;
  t.after(() => {
    act(() => card?.unmount());
    delete globalThis.goalPaseo;
    delete globalThis.threadViewAgents[parentId];
  });
  await act(async () => { card = create(React.createElement(Component, { item, layout: { compact, platform: compact ? "ios" : "web" }, agentId: parentId, theme: { colors: light } })); });
  await act(async () => t.mock.timers.tick(1500));
  await pill.open();
  const both = () => [texts(card).join(" "), pill.inPopover().join(" ")];
  for (const epoch of ["a", "b"]) {
    await connect(epoch);
    for (const text of both()) assert.doesNotMatch(text, /Schedule pending/);
    await act(async () => begin()({ ...read, epoch }));
    for (const text of both()) {
      assert.match(text, /Prepare a sample release.*Choose a release window.*Schedule pending/);
      assert.doesNotMatch(text, /Your decision|Should the sample|Open run/);
    }
  }
  await act(async () => begin()({ ...read, epoch: "b", bindings: [{ ...binding, revision: 5 }],
    snapshots: [{ ...peer, revision: 5, state: "succeeded", step: "merged", blocker: null, outcome: "Released" }] }));
  for (const text of both()) {
    assert.match(text, /Prepare a sample release.*merged.*Released/);
    assert.doesNotMatch(text, /Schedule pending|Open run/);
  }
});

test("activity ticks without a grant source read nothing, and a returned source reads again", async (t) => {
  const now = clock(t);
  const read = projection();
  const route = { channel, root: read.root };
  let calls = 0;
  const useRead = load(output).sharedReads(async ({ generation }) => { calls++; return { ...read, generation }; });
  const host = await pillOf(t, { registered: true, viewer: read.viewer, agentId: "native" });
  const tick = (linkedRunSource) => host.set(null, now * 1000, { viewer: read.viewer, linkedRunSource });
  await tick(false);
  let current;
  function Probe() {
    current = useRead(read.parentId, 0, route);
    return null;
  }
  let view;
  await act(async () => { view = create(React.createElement(Probe)); });
  t.after(() => act(() => view.unmount()));
  for (let i = 0; i < 3; i++) await tick(false);
  assert.equal(calls, 0);
  assert.equal(current, null);
  await tick(true);
  assert.equal(calls, 1);
  assert.ok(current.bindings.length);
  await tick(false);
  assert.equal(current, null, "a removed source clears the old result");
  await tick(false);
  assert.equal(calls, 1);
  await tick(true);
  assert.equal(calls, 2);
  assert.ok(current.bindings.length);
});
