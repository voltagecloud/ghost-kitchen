// The thread view of a buzz-threads session (voltage/paseo-public-workspaces.md,
// Decision 9): the provider registration and transformer, item validation,
// the renderer route check, Markdown safety, colors and contrast, the roster
// and the pause control. The renderers themselves run in
// test-thread-view-client.mjs.
import assert from "node:assert/strict";
import { test } from "node:test";
import { BLANKED_ENV as CONFIG_BLANKED, BRIDGE_MODEL, THREADS_ID, buzzProviders } from "./providers.mjs";
import { PALETTE } from "./channels/shared/colors.mjs";
import { FRESH_SECS, rosterGroups } from "./channels/shared/progress.mjs";
import { BLANKED_ENV, THREADS_MODEL, registerThreadsProvider, threadsCommand, threadsModelTransformer } from "./channels/server/provider.mjs";
import { RESUME_INTERVAL_MS, createThreadControl } from "./channels/server/thread-control.mjs";
import {
  ITEM_METHOD, KINDS, PLUGIN_ID, bubbleColors, controlArgs, controlLine, itemUpdates, onRoute, ownerLine, parseItem, progressLine,
  roster, routeOf, safeMarkdown, threadItemsTransformer,
} from "./channels/shared/thread-view.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const channel = "11111111-1111-4111-8111-111111111111";
const root = hex(1);
const owner = hex(0xa);
const NOW = 50_000;
/** A snapshot agent with a summary `age` seconds old at NOW, as `threadAgents` makes it. */
const summarized = (fields, age = 60) => ({ reason: "", source: "summary", at: NOW - age, text: "x", ...fields });
const base = (fields) => ({ v: 1, id: hex(9), channel, root, at: 1_000, author: hex(2), role: "person", name: "Sam", owner: null, ownerName: null, colorKey: hex(2), ...fields });

test("the plugin registers buzz-threads with its transformer and the sanitized bridge command", async () => {
  const registered = [];
  let options;
  const sdk = { runAcpProvider: (given) => { options = given; return { id: given.id }; } };
  assert.equal(registerThreadsProvider({ registerProvider: (provider) => registered.push(provider) }, sdk, owner), true);
  assert.deepEqual(registered, [{ id: THREADS_ID }]);
  assert.equal(options.id, "buzz-threads");
  assert.deepEqual(options.command.slice(-5), ["buzz", "acp-bridge", "--threads", "--owner", owner]);
  assert.deepEqual(options.command.slice(0, 1 + BLANKED_ENV.length), ["env", ...BLANKED_ENV.map((name) => `${name}=`)]);
  assert.equal(options.transformers.length, 2);
  assert.equal(options.transformers[0].sessionOpen().metadata.buzz.threadItems, true);
  assert.equal(await options.transformers[1].configure({ target: "model", value: THREADS_MODEL }), "handled");
  // Paseo reads `icon` as a plugin-relative SVG file and stops the plugin when it is missing.
  assert.equal(options.icon, undefined);
  // Where the plugin owns the provider (BUZZ_PASEO_PLUGIN_PROVIDERS=1), the
  // daemon's config override blanks the same secrets and has no `extends`,
  // which would shadow this provider. test-thread-view-client.mjs registers
  // through the real @getpaseo/plugin/server/acp module.
  assert.deepEqual(BLANKED_ENV, CONFIG_BLANKED);
  const override = buzzProviders([], owner, [], true)[THREADS_ID];
  assert.deepEqual(Object.keys(override.env), [...BLANKED_ENV]);
  assert.equal(override.extends, undefined);
  // The override preselects one model; the plugin must accept that model,
  // or every session open fails (the bridge has no ACP model option).
  assert.equal(THREADS_MODEL, BRIDGE_MODEL);
  assert.deepEqual(override.models.map(({ id, isDefault }) => [id, isDefault]), [[THREADS_MODEL, true]]);
  // Without registerProvider or runAcpProvider, nothing registers, and it says so.
  const logs = [];
  assert.equal(registerThreadsProvider({}, sdk, owner, (line) => logs.push(line)), false);
  assert.match(logs[0], /cannot register the buzz-threads plugin provider/);
  assert.throws(() => threadsCommand("not-a-key"), /64-character/);
});

test("the plugin provider accepts only the preselected model", async () => {
  const model = threadsModelTransformer();
  assert.equal(await model.configure({ target: "model", value: THREADS_MODEL }), "handled");
  for (const change of [{ target: "model", value: "other" }, { target: "model", value: null }, { target: "mode", value: THREADS_MODEL }]) {
    assert.equal(await model.configure(change), "pass");
  }
});

test("sessions ask the bridge for structured items, and item notifications become timeline items", () => {
  const transformer = threadItemsTransformer();
  assert.deepEqual(transformer.sessionOpen({ agentMetadata: null }), { metadata: { buzz: { threadItems: true } } });
  assert.equal(transformer.notification({ method: "_other/thing", params: {} }), null);
  const person = transformer.notification({ method: ITEM_METHOD, params: { sessionId: "s", item: base({ type: "message", body: "hi" }) } });
  assert.deepEqual(person.map((update) => [update.type, update.item.type, update.item.kind, update.item.pluginId, update.item.id]),
    [["timeline", "plugin", KINDS.person, PLUGIN_ID, hex(9)]]);
  const agent = itemUpdates(parseItem(base({ type: "message", role: "agent", owner, ownerName: "You", colorKey: owner, body: "**done**" })));
  assert.equal(agent[0].item.kind, KINDS.agent);
  for (const [type, extra, kind] of [
    ["progress", { state: "working", reason: "", text: "Reproduced" }, KINDS.progress],
    ["private", { reason: "owner keeps activity private" }, KINDS.private],
    ["control", { action: "stop" }, KINDS.control],
  ]) {
    assert.equal(itemUpdates(parseItem(base({ type, ...extra })))[0].item.kind, kind, type);
  }
  // Malformed items are dropped, never rendered.
  const logs = [];
  const strict = threadItemsTransformer({ log: (line) => logs.push(line) });
  for (const item of [base({ type: "message" }), base({ type: "message", body: "x", v: 2 }), base({ type: "message", body: "x", role: "admin" }),
    base({ type: "message", body: "x", channel: "nope" }), base({ type: "control", action: "explode" })]) {
    assert.equal(strict.notification({ method: ITEM_METHOD, params: { item } }), null, JSON.stringify(item));
  }
  assert.equal(logs.length, 5);
});

test("own agents' tool calls stay native tool rows, after one name chip per run", () => {
  const tool = (fields) => parseItem(base({ type: "tool", id: `tool:${hex(3)}:c1`, role: "agent", author: hex(3), name: "Atlas", owner, ownerName: "You",
    colorKey: owner, callId: "c1", title: "Run tests", status: "in_progress", input: { cmd: "just test" }, output: null, ...fields }));
  const first = itemUpdates(tool({ burst: true }));
  assert.deepEqual(first.map((update) => update.item.type), ["plugin", "tool_call"]);
  assert.equal(first[0].item.kind, KINDS.tools);
  assert.notEqual(first[0].item.id, first[1].item.id);
  assert.deepEqual(first[1].item, {
    type: "tool_call", id: `tool:${hex(3)}:c1`, callId: "c1", name: "Run tests", detail: { type: "unknown", input: { cmd: "just test" }, output: null },
    status: "running", error: null, metadata: { buzz: { agent: hex(3), name: "Atlas", owner, channel, root } },
  });
  const done = itemUpdates(tool({ status: "completed" }));
  assert.deepEqual(done.map((update) => [update.item.type, update.item.status]), [["tool_call", "completed"]]);
  const failed = itemUpdates(tool({ status: "failed" }))[0].item;
  assert.equal(failed.status, "failed");
  assert.ok(failed.error);
  assert.deepEqual(tool({ input: { blob: "x".repeat(20_000) } }).input, { note: "Too large to show here." });
});

test("renderer route check: an item renders only on the session's recorded channel and root", () => {
  const link = `buzz://message?channel=${channel}&id=${root}`;
  const route = routeOf({ "buzz-channels.thread": link, "buzz-channels.channel": channel });
  assert.deepEqual(route, { channel, root });
  assert.deepEqual(routeOf({ "buzz-channels.thread": link }), { channel, root }, "a session without a recorded channel uses its link");
  assert.equal(routeOf({ "buzz-channels.thread": link, "buzz-channels.channel": "22222222-2222-4222-8222-222222222222" }), null);
  assert.equal(routeOf({}), null);
  const full = "x".repeat(256 * 1024);
  assert.equal(parseItem(base({ type: "message", body: full + "!" })).body, full);
  const item = parseItem(base({ type: "message", body: "hi" }));
  assert.equal(onRoute(item, route), true);
  assert.equal(onRoute({ ...item, channel: "22222222-2222-4222-8222-222222222222" }, route), false);
  assert.equal(onRoute({ ...item, root: hex(5) }, route), false);
  assert.equal(onRoute(item, null), false);
});

test("Markdown safety: no raw HTML or script links, code stays as written", () => {
  assert.equal(safeMarkdown("<script>alert(1)</script> **bold**"), "\\<script>alert(1)\\</script> **bold**");
  assert.equal(safeMarkdown("<img src=x onerror=alert(1)>"), "\\<img src=x onerror=alert(1)>");
  assert.equal(safeMarkdown("[click](javascript:alert(1))"), "[click](#))");
  assert.ok(!safeMarkdown("[click](javascript:alert(1))").includes("javascript:"));
  assert.ok(!safeMarkdown("![x]( data:text/html,<b>)").includes("data:"));
  assert.ok(!safeMarkdown("<javascript:alert(1)>").startsWith("<"));
  assert.equal(safeMarkdown("[docs](https://example.com) and [mail](mailto:a@b.c)"), "[docs](https://example.com) and [mail](mailto:a@b.c)");
  assert.equal(safeMarkdown("use `a < b` here"), "use `a < b` here");
  assert.equal(safeMarkdown("```html\n<b>kept</b>\n```\n<b>x</b>"), "```html\n<b>kept</b>\n```\n\\<b>x\\</b>");
  assert.ok(!safeMarkdown("[click][x]\n\n[x]: javascript:alert(1)").includes("javascript:"));
  assert.ok(!safeMarkdown("[click](<javascript:alert(1)>)").includes("javascript:"));
  assert.ok(!safeMarkdown("[click](java\tscript:alert(1))").includes("script:"));
  assert.ok(!safeMarkdown("[x](javascript:0>0||alert(1))").includes("javascript:"));
  assert.ok(!safeMarkdown("[x](data:text/html,<script>alert(1)</script>)").includes("data:"));
  assert.equal(safeMarkdown("[warn]: disk full on the build node"), "[warn]: disk full on the build node");
  assert.equal(safeMarkdown("[ref]: https://example.com/ok"), "[ref]: https://example.com/ok");
});

// WCAG relative luminance and contrast.
const luminance = (hexColor) => {
  const [r, g, b] = [1, 3, 5].map((i) => Number.parseInt(hexColor.slice(i, i + 2), 16) / 255)
    .map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};
const contrast = (a, b) => {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
};
const over = (shade, background, alpha) => `#${[1, 3, 5].map((i) => Math.round(
  Number.parseInt(shade.slice(i, i + 2), 16) * alpha + Number.parseInt(background.slice(i, i + 2), 16) * (1 - alpha),
).toString(16).padStart(2, "0")).join("")}`;

test("contrast in light and dark: names in each shade, and body text on each bubble tint, reach 4.5:1", () => {
  const themes = [
    { foreground: "#18181b", backgrounds: ["#ffffff", "#f4f4f5"], shade: "light" },
    { foreground: "#fafafa", backgrounds: ["#18181b", "#27272a"], shade: "dark" },
  ];
  for (const theme of themes) {
    for (const background of theme.backgrounds) {
      for (const entry of PALETTE) {
        const shade = entry[theme.shade];
        assert.ok(contrast(shade, background) >= 4.5, `${shade} on ${background}`);
        // Bubble body text keeps the theme's foreground on a 10% tint.
        const tint = over(shade, background, 0x1a / 255);
        assert.ok(contrast(theme.foreground, tint) >= 4.5, `${theme.foreground} on ${tint}`);
      }
    }
  }
  const key = hex(7);
  const light = bubbleColors(key, { foreground: "#18181b" });
  const dark = bubbleColors(key, { foreground: "#fafafa" });
  const shortDark = bubbleColors(key, { foreground: "#fff" });
  const shortLight = bubbleColors(key, { foreground: "#111" });
  assert.notEqual(light.border, dark.border);
  assert.equal(shortDark.border, dark.border);
  assert.equal(shortLight.border, light.border);
  assert.equal(light.fill, `${light.border}1a`);
});

test("rows say names, roles and states in words, never by color alone", () => {
  assert.equal(ownerLine({ owner, ownerName: "You" }), "Your agent");
  assert.equal(ownerLine({ owner, ownerName: "Sam" }), "Sam's agent");
  assert.equal(ownerLine({ owner: null }), "Unverified agent");
  const now = 2_000;
  assert.equal(progressLine({ name: "Loki", state: "working", reason: "", text: "Reproduced the flaky test", at: now - 120 }, now),
    "Loki · summary · working · Reproduced the flaky test · 2m ago");
  assert.equal(progressLine({ name: "Loki", state: "working", reason: "", text: "old", at: now - 700 }, now),
    "Loki · summary · unknown: no fresh progress · 11m ago");
  assert.equal(progressLine({ name: "Atlas", state: "private", reason: "owner keeps activity private", text: "", at: now }, now),
    "Atlas · private · owner keeps activity private");
  assert.equal(progressLine({ name: "Probe", state: "needs-you", reason: "", text: "Pick a fix", at: now }, now),
    "Probe · summary · waiting on a decision · Pick a fix · just now");
  assert.equal(controlLine({ role: "person", name: "Avery", action: "stop" }), "Avery paused all agents");
  assert.equal(controlLine({ role: "you", name: "x", action: "resume" }), "You resumed the agents");
});

test("roster: each person with their agents and states, then agents of owners not in the thread", () => {
  const avery = { pubkey: hex(0xa1), name: "Avery" };
  const sam = { pubkey: hex(0xb1), name: "Sam" };
  const list = roster({
    participants: [avery, sam, { pubkey: hex(0xc1), name: "Atlas" }],
    agents: [
      { pubkey: hex(0xc1), name: "Atlas", owner: avery, state: "private", reason: "owner keeps activity private" },
      summarized({ pubkey: hex(0xd1), name: "Scout", owner: sam, state: "working" }),
      summarized({ pubkey: hex(0xe1), name: "Probe", owner: sam, state: "stopped" }),
      { pubkey: hex(0xf1), name: "Ghost", owner: null, state: "unknown", reason: "unverified agent" },
    ],
    meeting: true, paused: null,
  }, { nowSecs: NOW });
  assert.deepEqual(list.people.map((person) => person.text), [
    "Avery: Atlas private", "Sam: Scout working, Probe idle", "Unverified: Ghost unknown: unverified agent",
  ]);
  assert.equal(list.meeting, true);
  assert.equal(list.paused, null);
  assert.equal(roster(null), null);
  assert.deepEqual(roster({ participants: [avery], agents: [] }).people.map((person) => person.text), ["Avery"]);
});

test("roster states are decided at render time by the panels' rule: fresh, stale, paused, no clock", () => {
  const avery = { pubkey: hex(0xa1), name: "Avery" };
  const sam = { pubkey: hex(0xb1), name: "Sam" };
  const thread = (agents, paused = null) => ({ participants: [avery, sam], agents, meeting: true, paused });
  const scout = (fields, age) => summarized({ pubkey: hex(0xd1), name: "Scout", owner: sam, state: "working", ...fields }, age);
  const atlas = summarized({ pubkey: hex(0xc1), name: "Atlas", owner: avery, state: "stopped" });
  const cases = [
    ["a fresh working summary", [scout({}, 60)], null, NOW, "working", "Sam: Scout working"],
    ["at the freshness bound", [scout({}, FRESH_SECS)], null, NOW, "working", "Sam: Scout working"],
    ["one second past it", [scout({}, FRESH_SECS + 1)], null, NOW, "unknown", "Sam: Scout unknown: no fresh progress"],
    ["the same snapshot, read eleven minutes later", [scout({}, 60)], null, NOW + 660, "unknown", "Sam: Scout unknown: no fresh progress"],
    ["working without a summary (live state never comes from the snapshot)", [scout({ source: null })], null, NOW, "unknown", "Sam: Scout unknown: no fresh progress"],
    ["no clock is never fresh", [scout({}, 60)], null, undefined, "unknown", "Sam: Scout unknown: no fresh progress"],
    ["a paused thread", [scout({}, 60)], { pubkey: avery.pubkey, name: "Avery" }, NOW, "paused", "Sam: Scout paused"],
    ["a paused thread, stale", [scout({}, 700)], { pubkey: avery.pubkey, name: "Avery" }, NOW, "unknown", "Sam: Scout unknown: no fresh progress"],
    ["private stays private", [scout({ state: "private", reason: "owner keeps activity private", source: null })], null, NOW, "private", "Sam: Scout private"],
  ];
  for (const [why, agents, paused, nowSecs, state, line] of cases) {
    const list = roster(thread([atlas, ...agents], paused), { nowSecs });
    assert.equal(list.people[1].agents[0].state, state, why);
    assert.equal(list.people[1].text, line, why);
    // One rule with the channel panel: the same lines `rosterGroups` gives the board.
    assert.deepEqual(list.people.map((person) => person.text), rosterGroups([atlas, ...agents], nowSecs, Boolean(paused)).map((group) => group.text), why);
    assert.deepEqual(list.paused, paused, why);
  }
});

test("roster actions: without callbacks or a viewer the roster is unchanged", () => {
  const avery = { pubkey: hex(0xa1), name: "Avery" };
  const thread = {
    participants: [avery],
    agents: [summarized({ pubkey: hex(0xc1), name: "Atlas", owner: avery, state: "working" })],
    meeting: false, paused: null,
  };
  const plain = roster(thread, { nowSecs: NOW });
  // Exactly today's shape: no action or add keys at all.
  assert.deepEqual(plain, {
    people: [{ pubkey: avery.pubkey, name: "Avery", text: "Avery: Atlas working",
      agents: [{ pubkey: hex(0xc1), name: "Atlas", words: "working", state: "working" }] }],
    meeting: false, paused: null,
  });
  assert.deepEqual(roster(thread, { nowSecs: NOW, viewer: avery.pubkey }), plain);
  // Callbacks are not asked without a viewer.
  const never = () => { throw new Error("asked without a viewer"); };
  assert.deepEqual(roster(thread, { nowSecs: NOW, agentAction: never, addAction: never }), plain);
  assert.deepEqual(roster(thread, { nowSecs: NOW, viewer: "", agentAction: never, addAction: never }), plain);
});

test("roster actions: one action per agent and the add entry, for the viewer, validated", () => {
  const avery = { pubkey: hex(0xa1), name: "Avery" };
  const sam = { pubkey: hex(0xb1), name: "Sam" };
  const setup = { name: "agent.setup" }, invite = { name: "thread.invite" };
  const thread = {
    participants: [avery, sam],
    agents: [
      summarized({ pubkey: hex(0xc1), name: "Atlas", owner: avery, state: "working" }),
      summarized({ pubkey: hex(0xd1), name: "Scout", owner: sam, state: "working" }),
      summarized({ pubkey: hex(0xe1), name: "Probe", owner: sam, state: "stopped" }),
    ],
  };
  const asked = [];
  const list = roster(thread, {
    nowSecs: NOW,
    viewer: sam.pubkey,
    agentAction(agent, viewer) {
      asked.push([agent.name, viewer]);
      if (agent.name === "Atlas") return null; // not the viewer's agent
      if (agent.name === "Probe") return { label: "Set up", rpc: setup }; // args default to {}
      return { label: " Connect GitHub ", rpc: setup, args: { agent: agent.pubkey } };
    },
    addAction: (t, viewer) => ({ label: "Add people or agents", rpc: invite, viewer: "ignored", extra: 1, t: t === thread && viewer }),
  });
  assert.deepEqual(asked, [["Atlas", sam.pubkey], ["Scout", sam.pubkey], ["Probe", sam.pubkey]]);
  const [atlas] = list.people[0].agents;
  const [scout, probe] = list.people[1].agents;
  assert.equal("action" in atlas, false);
  assert.deepEqual(scout.action, { label: "Connect GitHub", rpc: setup, args: { agent: hex(0xd1) }, viewer: sam.pubkey });
  assert.deepEqual(probe.action, { label: "Set up", rpc: setup, args: {}, viewer: sam.pubkey });
  assert.deepEqual(list.add, { label: "Add people or agents", rpc: invite, viewer: sam.pubkey });
  // The text lines stay as they were.
  assert.deepEqual(list.people.map((person) => person.text), ["Avery: Atlas working", "Sam: Scout working, Probe idle"]);

  // Anything malformed, and a callback that throws, adds nothing.
  const bad = [
    undefined, null, "Set up", { label: "", rpc: setup }, { label: "x".repeat(65), rpc: setup }, { label: "Set up" },
    { label: "Set up", rpc: "agent.setup" }, { label: "Set up", rpc: {} }, { label: "Set up", rpc: setup, args: [1] },
    { label: "Set up", rpc: setup, args: "x" },
  ];
  for (const value of bad) {
    const out = roster(thread, { nowSecs: NOW, viewer: sam.pubkey, agentAction: () => value, addAction: () => value });
    assert.equal(out.people.flatMap((person) => person.agents).some((agent) => "action" in agent), false, JSON.stringify(value));
    if (value?.args === undefined || value === null) assert.equal("add" in out, false, JSON.stringify(value));
  }
  const thrown = roster(thread, { nowSecs: NOW, viewer: sam.pubkey, agentAction: () => { throw new Error("x"); }, addAction: () => { throw new Error("x"); } });
  assert.deepEqual(thrown, roster(thread, { nowSecs: NOW }));
});

test("pause control event: buzz paseo thread-control with the channel, root and action", async () => {
  assert.deepEqual(controlArgs({ channel, root, action: "stop" }),
    ["--format", "json", "paseo", "thread-control", "--channel", channel, "--root", root, "--action", "stop"]);
  for (const bad of [{ channel: "x", root, action: "stop" }, { channel, root: "x", action: "stop" }, { channel, root, action: "pause" }]) {
    assert.throws(() => controlArgs(bad), /invalid thread control/);
  }
  const calls = [];
  let clock = 0;
  let code = 0;
  const controls = createThreadControl({ exec: async (command, args) => { calls.push([command, ...args]); return { code, stdout: "{}", stderr: "" }; }, now: () => clock });
  assert.deepEqual(await controls.control({ channel, root, action: "stop" }), { accepted: true, action: "stop" });
  assert.deepEqual(calls[0], ["buzz", ...controlArgs({ channel, root, action: "stop" })]);
  // A stop is never rate limited; a second resume within the interval is.
  await controls.control({ channel, root, action: "stop" });
  await controls.control({ channel, root, action: "resume" });
  await assert.rejects(controls.control({ channel, root, action: "resume" }), /Wait a few seconds/);
  clock += RESUME_INTERVAL_MS;
  await controls.control({ channel, root, action: "resume" });
  code = 2;
  await assert.rejects(controls.control({ channel, root, action: "stop" }), /did not confirm the pause/);
  assert.equal(calls.length, 5);
});
