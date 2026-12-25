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

const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect"];
const stubs = {
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};
const root = await mkdtemp(join(tmpdir(), "buzz-channel-members-test-"));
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
const view = await bundle("./client/channel-members.tsx", "client.mjs", [{ name: "host-ui", setup(builder) {
  builder.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, ({ path }) => ({ path, namespace: "host" }));
  builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
} }]);
const contract = await bundle("./shared/channel-members.ts", "shared.mjs");

const OWNER = "f".repeat(64);
const ALICE = "a".repeat(64);
const BROKKR_ONE = "b".repeat(64);
const BROKKR_TWO = "c".repeat(64);
const DEE = "d".repeat(64);
const AGENT = "1".repeat(64);
const GATEWAY = "2".repeat(64);
const THEIRS = "3".repeat(64);
const OTHER = "4".repeat(64);
const BOT = "5".repeat(64);
const OUTSIDER = "6".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";
const OPS = "22222222-2222-4222-8222-222222222222";

/** Ops is open with Brokkr one; team is private with Alice, agents, a gateway and a bot. */
const snapshot = (patch = {}) => ({
  owner: OWNER,
  channels: [
    { channel_id: OPS, name: "ops", type: "forum", private: false, role: "owner", members: [
      { pubkey: OWNER, role: "owner" }, { pubkey: BROKKR_ONE, role: "member" },
    ], shared_agents: [] },
    { channel_id: TEAM, name: "team", type: "stream", private: true, role: "admin", members: [
      { pubkey: DEE, role: "owner" }, { pubkey: OWNER, role: "admin" }, { pubkey: ALICE, role: "member" },
      { pubkey: AGENT, role: "member" }, { pubkey: GATEWAY, role: "member" }, { pubkey: THEIRS, role: "member" }, { pubkey: BOT, role: "bot" },
    ], shared_agents: [AGENT, THEIRS] },
  ],
  identities: [
    { pubkey: OWNER, class: "self", name: "Taylor", community: true },
    { pubkey: ALICE, class: "person", name: "Alice", community: true },
    { pubkey: BROKKR_ONE, class: "person", name: "Brokkr", community: true },
    { pubkey: BROKKR_TWO, class: "person", name: "Brokkr", community: true },
    { pubkey: DEE, class: "person", name: "Dee", community: true },
    { pubkey: AGENT, class: "own_agent", name: "Scout", owner: OWNER },
    { pubkey: GATEWAY, class: "own_gateway", name: "Daemon", owner: OWNER },
    { pubkey: THEIRS, class: "agent", name: "Helper", owner: OTHER, community: true },
    { pubkey: OTHER, class: "person", name: "Robin" },
    { pubkey: BOT, class: "person", name: "Huddle", community: true },
  ],
  community_known: true,
  guest_assignment: true,
  warnings: [],
  ...patch,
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
  const controller = view.startChannelMembers({ read: call("read"), apply: call("apply") }, current);
  const configure = (patch = {}) => { Object.assign(current, patch); controller.configure({ ...current }); };
  const last = (method) => calls.findLast((entry) => entry.method === method);
  const count = (method) => calls.filter((entry) => entry.method === method).length;
  const answer = async (method, value) => { last(method).resolve(value); await flush(); };
  const fail = async (method) => { last(method).reject(new Error("refused")); await flush(); };
  const state = () => controller.getSnapshot();
  return { controller, calls, configure, last, count, answer, fail, state };
}

async function opened(data = snapshot(), channel = TEAM) {
  const h = harness();
  await h.answer("read", { snapshot: data, results: null });
  h.controller.selectChannel(channel);
  return h;
}

// Expand hook-free function components and fragments into plain nodes.
function render(h, { hosted = false } = {}) {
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
  walk(expand(view.ChannelMembersView({ snapshot: h.state(), controller: h.controller, hosted })));
  return {
    nodes,
    text: nodes.map(({ props }) => [props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => nodes.find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    select: (label) => nodes.find(({ type, props }) => type === "SettingsSelect" && props.label === label),
    row: (label) => nodes.find(({ type, props }) => type === "SettingsRow" && props.label === label),
    input: () => nodes.find(({ type }) => type === "SettingsInput"),
  };
}

test("npub keys round-trip and bad pastes are refused", () => {
  // NIP-19's own example.
  const hex = "7e7e9c42a91bfef19fa929e5fda1b72e0ebc1a4c1141673e2794234d86addf4e";
  const npub = "npub10elfcs4fr0l0r8af98jlmgdh9c8tcxjvz9qkw038js35mp4dma8qzvjptg";
  assert.equal(contract.npub(hex), npub);
  assert.equal(contract.parsePublicKey(npub), hex);
  assert.equal(contract.parsePublicKey(` nostr:${npub} `), hex);
  assert.equal(contract.parsePublicKey(npub.toUpperCase()), hex);
  assert.equal(contract.parsePublicKey(hex.toUpperCase()), hex);
  for (const bad of ["", npub.slice(0, -1) + "q", npub.slice(0, 10) + npub.slice(10).toUpperCase(), "nsec1" + npub.slice(5), hex.slice(1), `${hex}0`, "Alice"])
    assert.equal(contract.parsePublicKey(bad), null, bad);
  for (const key of [ALICE, OWNER, "0".repeat(64)]) assert.equal(contract.parsePublicKey(contract.npub(key)), key);
});

test("members are grouped by what they are, and candidates are community people not in the channel", () => {
  const data = snapshot();
  const groups = contract.memberGroups(data, TEAM);
  assert.equal(groups.self.pubkey, OWNER);
  assert.deepEqual(groups.people.map(({ pubkey }) => pubkey), [ALICE, DEE]);
  assert.deepEqual(groups.yours.map(({ pubkey }) => pubkey), [GATEWAY, AGENT]);
  assert.deepEqual(groups.others.map(({ pubkey }) => pubkey), [THEIRS, BOT], "a bot-role person is not editable");
  // Both Brokkrs are offered; agents, the owner, Robin (not on the list) are not.
  assert.deepEqual(contract.candidates(data, TEAM).map(({ pubkey }) => pubkey), [BROKKR_ONE, BROKKR_TWO]);
  // A key without a profile name is offered after every named person.
  const unnamed = { ...data, identities: [...data.identities, { pubkey: "0".repeat(64), class: "person", community: true }] };
  assert.deepEqual(contract.candidates(unnamed, TEAM).map(({ pubkey }) => pubkey), [BROKKR_ONE, BROKKR_TWO, "0".repeat(64)]);
  assert.deepEqual(contract.channelsWith(data, BROKKR_ONE).map(({ name }) => name), ["ops"]);
  assert.deepEqual(contract.candidates({ ...data, channels: data.channels.map((c) => ({ ...c, members: null })) }, TEAM), [], "an unknown roster offers nobody");
  assert.equal(contract.channelMembersSnapshot.safeParse({ ...data, identities: [{ pubkey: ALICE, class: "human" }] }).success, false);
  assert.equal(contract.channelMembersSnapshot.safeParse({ ...data, channels: [{ ...data.channels[0], role: "overlord" }] }).success, false);
});

test("a failed read shows unknown, and reads wait for blocking jobs", async () => {
  const h = harness({ blocked: true });
  assert.equal(h.count("read"), 0, "a running job defers the first read");
  h.configure({ blocked: false });
  assert.equal(h.count("read"), 1);
  await h.fail("read");
  const shown = render(h);
  assert.equal(h.state().data, null);
  assert.match(shown.text, /Channel members: unknown/);
  assert.equal(shown.select("Channel"), undefined);
  shown.action("Refresh").props.onPress();
  await h.answer("read", { snapshot: snapshot(), results: null });
  assert.equal(render(h).select("Channel").props.value, OPS, "the first channel is selected");
  // A channel whose roster could not be read is unknown, never empty.
  const unknown = snapshot();
  unknown.channels[1].members = null;
  h.controller.refresh();
  await h.answer("read", { snapshot: unknown, results: null });
  h.controller.selectChannel(TEAM);
  const text = render(h).text;
  assert.match(text, /Members of #team: unknown/);
  assert.doesNotMatch(text, /No other people|Add a person/);
});

test("an admin's view edits people, lists agents read-only, and says what adding grants", async () => {
  const h = await opened();
  const shown = render(h);
  assert.equal(shown.select("Channel").props.options[1].label, "#team · you are an admin");
  assert.equal(shown.select("Channel").props.options[0].label, "#ops · you are an owner");
  assert.ok(shown.row("You are an admin of #team."));
  const alice = shown.select("Alice (aaaaaaaa)");
  assert.deepEqual(alice.props.options.map(({ value }) => value), ["guest", "member", "admin", "absent"]);
  assert.equal(alice.props.value, "member");
  // The only owner is shown, never offered for removal or demotion.
  assert.equal(shown.select("Dee (dddddddd)"), undefined);
  assert.match(shown.row("Dee (dddddddd)").props.hint, /only owner of #team; they cannot be removed/);
  assert.match(shown.row("You, Taylor (ffffffff)").props.hint, /Admin\. You cannot remove or demote yourself here/);
  for (const [label, hint] of [
    ["Scout (11111111)", "Your agent · Member."],
    ["Daemon (22222222)", "Your hosted daemon's gateway · Member."],
    ["Helper (33333333)", "Agent of Robin (44444444) · Member."],
    ["Huddle (55555555)", "Bot · Bot."],
  ]) {
    assert.equal(shown.row(label).props.hint, hint);
    assert.equal(shown.select(label), undefined, `${label} is read-only`);
  }
  assert.match(shown.text, /Add, remove or share your own agents in Agents in channels/);
  const grants = shown.row("Add a person to #team").props.hint;
  assert.match(grants, /#team is private: a person you add can read all of its messages, including those sent before they joined/);
  assert.match(grants, /They can invoke the 2 agents shared with #team: Scout \(11111111\), Helper \(33333333\)\./);
  const candidates = shown.select("Community members not in this channel").props.options.map(({ label }) => label);
  assert.deepEqual(candidates, ["Choose a person", "Brokkr (bbbbbbbb) · in #ops", "Brokkr (cccccccc) · in none of your channels"]);
  h.controller.selectChannel(OPS);
  assert.match(render(h).row("Add a person to #ops").props.hint, /#ops is open, so everyone in the community can already read it/);
  assert.match(render(h).row("Add a person to #ops").props.hint, /No agent is shared with #ops now\./);
});

test("the owner adds a person directly as a guest and changes a member to guest, in one change each", async () => {
  const h = await opened();
  // A guest add is one change to guest; it never passes through member.
  h.controller.choose(TEAM, BROKKR_TWO, "guest");
  h.controller.choose(TEAM, ALICE, "guest");
  assert.deepEqual(h.state().desired, { [`${TEAM}:${BROKKR_TWO}`]: "guest", [`${TEAM}:${ALICE}`]: "guest" });
  const shown = render(h);
  assert.ok(shown.row("Add Brokkr (cccccccc) to #team as a read-only guest"));
  assert.match(shown.row("Add Brokkr (cccccccc) to #team as a read-only guest").props.hint, /Not in channel → Guest\./);
  assert.ok(shown.row("Make Alice (aaaaaaaa) a read-only guest of #team, no longer member"));
  assert.ok(shown.select("Add a community member as a read-only guest"));
  // An agent, the owner or a non-community key never becomes a guest.
  for (const pubkey of [AGENT, OWNER, OUTSIDER]) h.controller.choose(TEAM, pubkey, "guest");
  assert.equal(Object.keys(h.state().desired).length, 2);
});

test("without relay support the guest option and picker are hidden, and a guest change is not recorded", async () => {
  const data = snapshot({ guest_assignment: false });
  data.channels[1].members.push({ pubkey: BROKKR_TWO, role: "guest" });
  const h = await opened(data);
  const shown = render(h);
  assert.deepEqual(shown.select("Alice (aaaaaaaa)").props.options.map(({ value }) => value), ["member", "admin", "absent"]);
  // An existing guest still shows, and can be promoted or removed.
  const guest = shown.select("Brokkr (cccccccc)");
  assert.equal(guest.props.value, "guest");
  assert.deepEqual(guest.props.options.map(({ value }) => value), ["guest", "member", "admin", "absent"]);
  assert.equal(shown.select("Add a community member as a read-only guest"), undefined);
  assert.match(shown.text, /Guest roles need a relay update/);
  h.controller.choose(TEAM, ALICE, "guest");
  assert.deepEqual(h.state().desired, {});
  h.controller.choose(TEAM, BROKKR_TWO, "admin");
  assert.deepEqual(h.state().desired, { [`${TEAM}:${BROKKR_TWO}`]: "admin" });
  // An older CLI that sends no flag is treated as unsupported.
  const { guest_assignment, ...older } = snapshot();
  assert.equal(contract.channelMembersSnapshot.parse(older).guest_assignment, false);
  assert.match(contract.channelMemberReasonMessage("guest_needs_relay_support", "Alice", "#team"), /Guest roles need a relay update/);
  // With support the picker is shown and no note.
  const supported = render(await opened());
  assert.ok(supported.select("Add a community member as a read-only guest"));
  assert.doesNotMatch(supported.text, /Guest roles need a relay update/);
});

test("guests are listed in the roster with their role", async () => {
  const data = snapshot();
  data.channels[1].members.find(({ pubkey }) => pubkey === ALICE).role = "guest";
  const h = await opened(data);
  const shown = render(h);
  assert.equal(shown.select("Alice (aaaaaaaa)").props.value, "guest");
  assert.match(shown.select("Alice (aaaaaaaa)").props.hint, /Now: Guest\./);
  assert.ok(contract.memberGroups(data, TEAM).people.some(({ pubkey, role }) => pubkey === ALICE && role === "guest"));
});

test("the hosted daemon shows guests read-only and says to assign guests from Ghost Kitchen Setup", async () => {
  const data = snapshot({ acting_as: "gateway", permissions: ["channel-members", "channel-admins"] });
  data.channels[1].members.find(({ pubkey }) => pubkey === ALICE).role = "guest";
  const h = await opened(data);
  const shown = render(h);
  assert.equal(shown.select("Alice (aaaaaaaa)"), undefined, "a delegated guest is read-only");
  assert.match(shown.row("Alice (aaaaaaaa)").props.hint, /Now: Guest\./);
  assert.match(shown.text, /Assign guests from Ghost Kitchen Setup/);
  assert.equal(shown.select("Add a community member as a read-only guest"), undefined);
  // Asking for guest as the delegated owner records nothing.
  for (const pubkey of [ALICE, BROKKR_TWO]) h.controller.choose(TEAM, pubkey, "guest");
  assert.deepEqual(h.state().desired, {});
  for (const from of ["absent", "member", "admin"]) assert.equal(contract.delegatedTransition(data, TEAM, from, "guest"), false);
  assert.match(contract.channelMemberReasonMessage("guest_from_setup", "Alice", "#team"), /Assign guests from Ghost Kitchen Setup/);
});

test("a person's add names the agents they could invoke, and says when that is unknown", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot({ channels: snapshot().channels.map((channel) => ({ ...channel, shared_agents: channel.channel_id === TEAM ? [AGENT] : null })) }), results: null });
  h.controller.selectChannel(TEAM);
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  let shown = render(h);
  assert.equal(shown.row("Add Brokkr (cccccccc) to #team as a member").props.hint, `Key: ${contract.npub(BROKKR_TWO)}. Not in channel → Member. They can invoke the agent shared with #team: Scout (11111111).`);
  h.controller.selectChannel(OPS);
  shown = render(h);
  assert.match(shown.row("Add a person to #ops").props.hint, /Which agents are shared with #ops could not be read; a person there can invoke every agent shared with it\./);
  // A role change is not an add: it names no agents.
  h.controller.choose(TEAM, ALICE, "admin");
  assert.equal(render(h).row("Make Alice (aaaaaaaa) an admin of #team").props.hint, `Key: ${contract.npub(ALICE)}. Member → Admin.`);
});

test("a plain member sees people read-only and can only add", async () => {
  const data = snapshot();
  data.channels[1].role = "member";
  data.channels[1].members[1].role = "member";
  const h = await opened(data);
  const shown = render(h);
  assert.equal(shown.select("Alice (aaaaaaaa)"), undefined);
  assert.equal(shown.row("Alice (aaaaaaaa)").props.hint, "Now: Member.");
  assert.match(shown.text, /Only owners and admins can remove people or change roles/);
  assert.ok(shown.select("Community members not in this channel"));
});

test("only people get pending choices: never agents, gateways, bots, yourself or outsiders", async () => {
  const h = await opened();
  for (const [pubkey, role] of [[AGENT, "absent"], [GATEWAY, "admin"], [THEIRS, "absent"], [BOT, "member"], [OWNER, "member"], [OUTSIDER, "member"], [OTHER, "member"], [DEE, "member"], [DEE, "absent"], [BROKKR_ONE, "admin"]])
    h.controller.choose(TEAM, pubkey, role);
  assert.deepEqual(h.state().desired, {}, "nothing was recorded");
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  h.controller.choose(TEAM, ALICE, "admin");
  h.controller.choose(TEAM, ALICE, "member");
  assert.deepEqual(h.state().desired, { [`${TEAM}:${BROKKR_TWO}`]: "member" }, "choosing the current role drops the choice");
});

test("the delegated transitions follow the grant and the owner's role, and an admin is demoted first", () => {
  const roles = ["absent", "member", "admin", "owner", "guest"];
  const desired = ["absent", "member", "admin"];
  for (const permissions of [[], ["channel-members"], ["channel-admins"], ["channel-members", "channel-admins"]])
    for (const mine of ["owner", "admin", "member"]) {
      const data = snapshot({ acting_as: "gateway", permissions });
      data.channels[1].role = mine;
      const elevated = mine !== "member";
      for (const from of roles)
        for (const to of desired) {
          const expected =
            (from === "absent" && to === "member" && permissions.includes("channel-members")) ||
            (from === "member" && to === "absent" && elevated && permissions.includes("channel-members")) ||
            (((from === "member" && to === "admin") || (from === "admin" && to === "member")) && elevated && permissions.includes("channel-admins"));
          assert.equal(contract.delegatedTransition(data, TEAM, from, to), expected, `${permissions} ${mine} ${from}->${to}`);
        }
    }
  // The owner's own snapshot is never limited by a grant.
  assert.equal(contract.permits(snapshot(), "channel-admins"), true);
  assert.equal(contract.channelMemberResult.safeParse({ channel_id: TEAM, pubkey: ALICE, requested: "absent", confirmed: "admin", ok: false, reason: "demote_first" }).success, true);
});

test("the hosted daemon shows its owner's role and grant, and offers only what they allow", async () => {
  // Manage channel members only.
  let h = await opened(snapshot({ acting_as: "gateway", permissions: ["channel-members"] }));
  let shown = render(h);
  assert.match(shown.text, /Acting for your owner key as this hosted daemon/);
  assert.match(shown.text, /Your owner's grant allows: Manage channel members\./);
  assert.equal(shown.select("Channel").props.options[1].label, "#team · your owner is an admin");
  assert.ok(shown.row("Your owner is an admin of #team."));
  assert.match(shown.text, /can add people as members, remove members here/);
  assert.deepEqual(shown.select("Alice (aaaaaaaa)").props.options.map(({ value }) => value), ["member", "absent"]);
  assert.equal(shown.select("Dee (dddddddd)"), undefined, "ownership never changes here");
  assert.ok(shown.row("Add a person to #team"));
  assert.match(shown.row(`Your owner, Taylor (${OWNER.slice(0, 8)})`).props.hint, /never changes here/);
  h.controller.choose(TEAM, ALICE, "admin");
  assert.deepEqual(h.state().desired, {}, "promotion needs Manage channel admins");
  h.controller.choose(TEAM, ALICE, "absent");
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  assert.match(render(h).nodes.find(({ props }) => props.actionLabel === "Apply changes" || props.actionLabel === "Remove and apply")?.props.label ?? "", /hosted daemon's grant/);

  // An admin needs Manage channel admins to be demoted before removal.
  const admin = snapshot({ acting_as: "gateway", permissions: ["channel-members"] });
  admin.channels[1].members[2].role = "admin";
  h = await opened(admin);
  shown = render(h);
  assert.equal(shown.select("Alice (aaaaaaaa)"), undefined);
  assert.match(shown.row("Alice (aaaaaaaa)").props.hint, /made a member before removal, which needs Manage channel admins/);
  h.controller.choose(TEAM, ALICE, "absent");
  assert.deepEqual(h.state().desired, {}, "an admin is never removed directly");

  // Manage channel admins only: promote and demote, no adds or removals.
  h = await opened(snapshot({ acting_as: "gateway", permissions: ["channel-admins"] }));
  shown = render(h);
  assert.deepEqual(shown.select("Alice (aaaaaaaa)").props.options.map(({ value }) => value), ["member", "admin"]);
  assert.equal(shown.row("Add a person to #team"), undefined);
  assert.deepEqual(contract.candidates(h.state().data, TEAM), []);

  // Where the owner only posts, people are read-only and adds remain.
  const member = snapshot({ acting_as: "gateway", permissions: ["channel-members", "channel-admins"] });
  member.channels[1].role = "member";
  member.channels[1].members[1].role = "member";
  h = await opened(member);
  shown = render(h);
  assert.equal(shown.select("Alice (aaaaaaaa)"), undefined);
  assert.match(shown.text, /your owner's role limits this/);
  assert.ok(shown.row("Add a person to #team"));
});

test("on the hosted daemon, reads and applies act for the owner and grant refusals have fixed text", async () => {
  const server = await bundle("./server/channel-members.ts", "server.mjs", [{ name: "plugin", setup(builder) {
    builder.onResolve({ filter: /^@getpaseo\/plugin$/ }, ({ path }) => ({ path, namespace: "plugin" }));
    builder.onLoad({ filter: /.*/, namespace: "plugin" }, () => ({ contents: "export const defineRpc = (x) => x;", loader: "js" }));
  } }]);
  const handlers = new Map();
  const runs = [];
  let reply = { code: 0, stdout: JSON.stringify(snapshot({ acting_as: "gateway", permissions: ["channel-members"] })), stderr: "" };
  const jobs = [];
  server.registerChannelMembers({ handle: (rpc, handler) => handlers.set(rpc.name, handler) }, {
    sync: async () => {}, revision: () => "hosted", ready: () => true, running: () => false,
    setBusy: () => {}, setJob: (job) => jobs.push(job),
    run: async (args, input) => { runs.push({ args, input }); return typeof reply === "function" ? reply(args) : reply; },
    owner: OWNER,
  });
  const read = await handlers.get("setup.channel-members.read")({ targetRevision: "hosted" });
  // Pending gateway changes retry first; the roster read after them is what shows.
  assert.deepEqual(runs[0].args, ["paseo", "channel-members", "converge", `--owner=${OWNER}`]);
  assert.deepEqual(runs[1].args, ["paseo", "channel-members", "show", `--owner=${OWNER}`]);
  assert.equal(read.snapshot.acting_as, "gateway");
  assert.deepEqual(read.snapshot.permissions, ["channel-members"]);

  reply = { code: 0, stdout: JSON.stringify({ results: [{ channel_id: TEAM, pubkey: ALICE, requested: "absent", confirmed: "admin", ok: false, reason: "demote_first" }] }), stderr: "" };
  await handlers.get("setup.channel-members.apply")({ targetRevision: "hosted", changes: [{ channel_id: TEAM, pubkey: ALICE, role: "absent" }] });
  await flush();
  assert.deepEqual(runs[2].args, ["paseo", "channel-members", "set", `--owner=${OWNER}`]);
  assert.equal(jobs.at(-1).phase, "error");

  // Expired and missing grants print the same show stderr; the delegation summary decides.
  const shown = { code: 3, stdout: "", stderr: "auth: the owner's grant does not include Manage channel members SECRET-RELAY-TEXT" };
  const summary = (value) => ({ code: 0, stdout: JSON.stringify(value), stderr: "" });
  const readWith = async (delegation) => {
    const before = runs.length;
    reply = (args) => (args[1] === "delegation" ? delegation : args[2] === "show" ? shown : { code: 0, stdout: "", stderr: "" });
    const outcome = await handlers.get("setup.channel-members.read")({ targetRevision: "hosted" }).catch((error) => error);
    assert.ok(runs.slice(before).some(({ args }) => args.join(" ") === `paseo delegation --owner=${OWNER}`), "the delegation summary was read");
    assert.ok(!JSON.stringify(outcome instanceof Error ? outcome.message : outcome).includes("SECRET"));
    return outcome;
  };
  assert.deepEqual(await readWith(summary({ active: false, permissions: ["channel-members"], expires_at: 1 })), { unavailable: "delegation_inactive" });
  assert.deepEqual(await readWith(summary({ active: false, permissions: [], expires_at: null })), { unavailable: "delegation_inactive" });
  assert.deepEqual(await readWith(summary({ active: true, permissions: ["channel-create"], expires_at: null })), { unavailable: "permission_missing" });
  // Inconclusive evidence is the generic retry: an active grant that has the permission, a failed or malformed summary.
  for (const inconclusive of [
    summary({ active: true, permissions: ["channel-members"], expires_at: null }),
    { code: 1, stdout: "", stderr: "boom SECRET-RELAY-TEXT" },
    { code: 0, stdout: "not json", stderr: "" },
    summary({ active: "yes" }),
  ]) {
    const outcome = await readWith(inconclusive);
    assert.ok(outcome instanceof Error && /Who is in them is unknown; retry/.test(outcome.message), JSON.stringify(inconclusive));
  }
  // Other failures never ask for the summary.
  const before = runs.length;
  reply = { code: 3, stdout: "", stderr: "connection reset SECRET-RELAY-TEXT" };
  await assert.rejects(handlers.get("setup.channel-members.read")({ targetRevision: "hosted" }), (error) =>
    /Who is in them is unknown; retry/.test(error.message) && !error.message.includes("SECRET"));
  assert.ok(!runs.slice(before).some(({ args }) => args[1] === "delegation"));
  assert.equal(await server.channelMembersUnavailable("connection reset", async () => { throw new Error("unused"); }), null);
  // The apply path states no cause the CLI text cannot prove.
  assert.doesNotMatch(server.channelMembersFailure("the gateway has no active delegation"), /not active|has not granted/);
  assert.equal(server.channelMembersFailure("no active delegation"), server.channelMembersFailure("does not include Manage channel members"));
});

test("the review names each person by name and key, and removal needs a confirmation", async () => {
  const h = await opened();
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  h.controller.choose(TEAM, ALICE, "absent");
  let shown = render(h);
  const add = shown.row("Add Brokkr (cccccccc) to #team as a member");
  assert.equal(add.props.hint, `Key: ${contract.npub(BROKKR_TWO)}. Not in channel → Member. They can invoke the 2 agents shared with #team: Scout (11111111), Helper (33333333).`);
  assert.ok(shown.row("Remove Alice (aaaaaaaa) from #team"));
  shown.action("Apply changes").props.onPress();
  assert.equal(h.count("apply"), 0, "a removal waits for confirmation");
  shown = render(h);
  const confirm = shown.row("Remove Alice (aaaaaaaa) from #team?");
  assert.match(confirm.props.hint, new RegExp(`Key: ${contract.npub(ALICE)}\\. Alice \\(aaaaaaaa\\) can no longer read or post in #team, or invoke the agents shared there\\.`));
  shown.action("Keep editing").props.onPress();
  assert.equal(h.state().confirming, false);
  h.controller.apply();
  render(h).action("Remove and apply").props.onPress();
  assert.deepEqual(h.last("apply").input.changes, [
    { channel_id: TEAM, pubkey: ALICE, role: "absent" },
    { channel_id: TEAM, pubkey: BROKKR_TWO, role: "member" },
  ]);
  // Promotion and demotion need no confirmation.
  const p = await opened();
  p.controller.choose(TEAM, ALICE, "admin");
  assert.ok(render(p).row("Make Alice (aaaaaaaa) an admin of #team"));
  p.controller.apply();
  assert.deepEqual(p.last("apply").input.changes, [{ channel_id: TEAM, pubkey: ALICE, role: "admin" }]);
});

test("a pasted key is shown with its profile before it can be added", async () => {
  const h = await opened();
  const paste = (text) => { render(h).input().props.onChangeText(text); return render(h); };
  assert.match(paste("not a key").text, /Not an npub or a 64-character hex public key/);
  assert.match(paste(contract.npub(OWNER)).text, /That is your own key/);
  assert.match(paste(contract.npub(THEIRS)).text, /Helper \(33333333\) is an agent of Robin \(44444444\)\. Agents and gateways are never added here/);
  assert.match(paste(AGENT).text, /Scout \(11111111\) is one of your agents/);
  assert.match(paste(contract.npub(OUTSIDER)).text, new RegExp(`No member of this Ghost Kitchen community has the key ${contract.npub(OUTSIDER)}\\. Only community members can be added\\. Ask the relay operator to admit them first`));
  assert.match(paste(contract.npub(OTHER)).text, /No member of this Ghost Kitchen community/, "a known name off the community list cannot be added");
  assert.match(paste(contract.npub(ALICE)).text, /Alice \(aaaaaaaa\) is already in #team as member/);
  assert.equal(render(h).action("Add as member"), undefined);
  const shown = paste(contract.npub(BROKKR_ONE));
  const add = shown.action("Add as member");
  assert.equal(add.props.label, `Brokkr (bbbbbbbb). ${contract.npub(BROKKR_ONE)}. Already in #ops.`);
  const before = h.state().lookupGeneration;
  add.props.onPress();
  assert.deepEqual(h.state().desired, { [`${TEAM}:${BROKKR_ONE}`]: "member" });
  assert.equal(h.state().lookup, "");
  assert.equal(h.state().lookupGeneration, before + 1, "the input is cleared");
  // Without a trusted community list nobody can be added.
  const none = await opened(snapshot({ community_known: false }));
  const text = render(none).text;
  assert.match(text, /Nobody can be added\. The relay's community member list could not be read/);
  none.controller.choose(TEAM, BROKKR_TWO, "member");
  assert.deepEqual(none.state().desired, {}, "no candidate without the list");
});

test("an accepted apply waits for the job, then shows the re-read state and coded failures", async () => {
  const h = await opened();
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  h.controller.apply();
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  assert.deepEqual(h.state().desired, {}, "intent is never kept as if confirmed");
  h.configure({ blocked: true, job: { phase: "running", message: "Applying 1 member change…", serial: 1 } });
  assert.equal(h.count("read"), 1);
  h.configure({ blocked: false, job: { phase: "error", message: "1 of 1 member change did not complete.", serial: 2 } });
  assert.equal(h.count("read"), 2);
  await h.answer("read", {
    snapshot: snapshot(),
    results: [{ channel_id: TEAM, pubkey: BROKKR_TWO, requested: "member", confirmed: "absent", ok: false, reason: "person_refuses_additions" }],
  });
  const failure = render(h).row("Brokkr (cccccccc) in #team");
  assert.equal(failure.props.hint, "Requested: Member. Confirmed after the apply: Not in channel.");
  assert.equal(failure.props.error, "Brokkr (cccccccc)'s own channel-add setting refuses additions by other people, so they were not added to #team. Ask them to change that setting first.");
  for (const reason of contract.channelMemberReasons)
    assert.ok(contract.channelMemberReasonMessage(reason, "Alice (aaaaaaaa)", "#team").length > 20, reason);
  assert.match(contract.channelMemberReasonMessage("not_allowed", "Alice", "#team"), /not allowed to make this change in #team/);
  assert.match(contract.channelMemberReasonMessage("channel_archived", "Alice", "#team"), /#team is archived/);
  assert.match(contract.channelMemberReasonMessage("not_community_member", "Alice", "#team"), /not a member of this Ghost Kitchen community/);
});

test("another section's job that ends with the same words as the last still re-reads the rosters", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 channel change.", serial });
  const h = await opened();
  h.configure({ job: done(1) });
  assert.equal(h.count("read"), 2, "a job end re-reads");
  await h.answer("read", { snapshot: snapshot(), results: null });
  h.configure({ job: done(1) });
  assert.equal(h.count("read"), 2, "the same job state is not a new end");
  // The next job ran and ended between two polls with the same words.
  h.configure({ job: done(3) });
  assert.equal(h.count("read"), 3, "its end still re-reads");
});

test("an apply's job that ends with the same words as the last ends the wait at its new serial", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 member change.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { snapshot: snapshot(), results: null });
  h.controller.selectChannel(TEAM);
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  h.controller.apply();
  await h.answer("apply", { accepted: true });
  h.configure({ job: done(1) });
  assert.equal(h.state().awaitingJob, true, "the same job state is not the apply's end");
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("an apply whose job end is seen before its accepted reply still ends the wait", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 member change.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", { snapshot: snapshot(), results: null });
  h.controller.selectChannel(TEAM);
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  h.controller.apply();
  // Status reports the job's end before the reply that accepts the apply.
  h.configure({ job: done(3) });
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("a target change drops choices and fences late results; refresh recovers a lost job end", async () => {
  const h = await opened();
  h.controller.choose(TEAM, BROKKR_TWO, "member");
  h.controller.refresh();
  const stale = h.last("read");
  h.configure({ targetRevision: "target-2" });
  assert.equal(h.count("read"), 3, "the new target reads at once");
  stale.resolve({ snapshot: snapshot(), results: null });
  await flush();
  assert.equal(h.state().data, null, "a late result for the old target is dropped");
  assert.deepEqual(h.state().desired, {});
  assert.equal(h.last("read").input.targetRevision, "target-2");
  const r = await opened();
  r.controller.choose(TEAM, ALICE, "admin");
  r.controller.apply();
  await r.answer("apply", { accepted: true });
  assert.equal(r.state().awaitingJob, true);
  render(r).action("Refresh").props.onPress();
  assert.equal(r.state().awaitingJob, false);
  assert.equal(r.count("read"), 2);
});

test("every action has one visible label, and same-named people stay distinct", async () => {
  const data = snapshot();
  data.channels[1].members.push({ pubkey: BROKKR_ONE, role: "member" }, { pubkey: BROKKR_TWO, role: "guest" });
  const h = await opened(data);
  h.controller.choose(TEAM, ALICE, "absent");
  h.controller.apply();
  const shown = render(h);
  const labels = shown.nodes.filter(({ type }) => type === "SettingsAction" || type === "SettingsSelect" || type === "SettingsInput").map(({ props }) => props.label);
  assert.equal(new Set(labels).size, labels.length, labels.join(" | "));
  for (const node of shown.nodes.filter(({ type }) => type === "SettingsAction")) assert.ok(node.props.actionLabel);
  assert.ok(shown.select("Brokkr (bbbbbbbb)") && shown.select("Brokkr (cccccccc)"));
  assert.deepEqual(shown.select("Brokkr (cccccccc)").props.options.map(({ value }) => value), ["guest", "member", "admin", "absent"]);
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
  const hold = (ms) => { if (ms) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };
  // The CLI derives the owner public key locally (`buzz paseo identity`).
  if (command === "paseo" && action === "identity") { const ecdh = require("node:crypto").createECDH("secp256k1"); ecdh.setPrivateKey(process.env.BUZZ_PRIVATE_KEY, "hex"); print({ pubkey: ecdh.getPublicKey("hex", "compressed").slice(2) }); process.exit(0); }
  if (command === "paseo" && action === "onboarding") print({ channels: [], agents: [], gateway_admitted: false });
  else if (action === "profile") print({ stored: false, github_login: null, git_name: null, git_email: null, github_token: null, git_signing_key: null, via_profile: null, op_token: null, codex_login: null, models: null });
  else if (action === "workspace") print([]);
  else if (action === "channel-members" && rest[0] === "show") {
    if (state.failShow) { console.error(state.failShow); process.exit(2); }
    print(state.snapshot);
  } else if (action === "channel-members" && rest[0] === "set") {
    const { changes } = JSON.parse(input);
    hold(state.holdSet);
    state.sets = [...(state.sets ?? []), changes];
    const results = changes.map((change) => {
      const view = state.snapshot.channels.find(({ channel_id }) => channel_id === change.channel_id);
      const before = view.members.find(({ pubkey }) => pubkey === change.pubkey)?.role ?? "absent";
      const refused = change.role === "absent" && state.refuseRemoval;
      if (!refused) {
        view.members = view.members.filter(({ pubkey }) => pubkey !== change.pubkey);
        if (change.role !== "absent") view.members.push({ pubkey: change.pubkey, role: change.role });
      }
      return { channel_id: change.channel_id, pubkey: change.pubkey, requested: change.role, write: change.role === "absent" ? "remove" : change.role, confirmed: refused ? before : change.role, ok: !refused, reason: refused ? "not_allowed" : null, detail: refused ? "relay error 400: invalid: SECRET_RELAY_TEXT" : null };
    });
    save();
    print({ results, warnings: [] });
    if (results.some(({ ok }) => !ok)) { console.error("SECRET_RELAY_TEXT"); process.exit(4); }
  } else assert.fail("Unexpected Ghost Kitchen command " + [command, action, ...rest].join(" "));
}

test("installed plugin reads and applies through the owner CLI without leaking relay text", { timeout: 120_000 }, async (t) => {
  const { createHostClient } = await import(load.resolve("@getpaseo/client/node"));
  const paseocli = join(prefix, "node_modules", ".bin", "paseo");
  const exec = promisify(execFile);
  const home = await mkdtemp(join(tmpdir(), "buzz-channel-members-"));
  const statePath = join(home, "fixture.json");
  const state = () => readFile(statePath, "utf8").then(JSON.parse);
  const update = (value) => writeFile(statePath, JSON.stringify(value));
  await update({ snapshot: snapshot() });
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
  const client = createHostClient(host, { clientId: "buzz-channel-members-test", clientType: "cli" });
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
  assert.ok(clientBundle.includes("People in channels"));
  assert.ok(clientBundle.includes("Agents in channels"), "the existing section still ships");
  const rpc = (method, input = {}) => client.invokePluginRpc("buzz-setup", "setup." + method, input);
  const revision = async () => (await rpc("status")).targetRevision;
  const hostConfig = await client.invokePluginRpc("buzz-setup", "settings.buzz-host.read", {});
  await client.invokePluginRpc("buzz-setup", "settings.buzz-host.write", {
    revision: hostConfig.revision,
    values: { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: pluginDir },
  });
  await rpc("identity");
  await assert.rejects(rpc("channel-members.read", { targetRevision: await revision() }), /Check your owner identity and Ghost Kitchen access/);
  assert.equal((await rpc("access")).admission, "admitted");
  await assert.rejects(rpc("channel-members.read", { targetRevision: "stale" }), /Ghost Kitchen connection changed/);

  const read = await rpc("channel-members.read", { targetRevision: await revision() });
  assert.equal(read.results, null);
  assert.deepEqual(read.snapshot.channels.map(({ name }) => name), ["ops", "team"]);

  await update({ ...(await state()), refuseRemoval: true, holdSet: 1500 });
  const changes = [
    { channel_id: TEAM, pubkey: ALICE, role: "absent" },
    { channel_id: TEAM, pubkey: BROKKR_TWO, role: "member" },
  ];
  await rpc("channel-members.apply", { targetRevision: await revision(), changes });
  await assert.rejects(rpc("channel-members.read", { targetRevision: await revision() }), /already running/);
  const finished = await until(() => rpc("status"), ({ job }) => job?.phase !== "running", "the apply job");
  assert.equal(finished.job.phase, "error");
  assert.match(finished.job.message, /1 of 2 member changes did not complete/);
  assert.deepEqual((await state()).sets, [changes]);
  const afterApply = await rpc("channel-members.read", { targetRevision: await revision() });
  assert.deepEqual(afterApply.results.map(({ pubkey, ok, reason }) => [pubkey, ok, reason]), [[ALICE, false, "not_allowed"], [BROKKR_TWO, true, null]]);
  assert.ok(!JSON.stringify(afterApply).includes("SECRET_RELAY_TEXT"), "relay text never reaches the client");
  assert.ok(!finished.job.message.includes("SECRET_RELAY_TEXT"));
  await assert.rejects(
    rpc("channel-members.apply", { targetRevision: await revision(), changes: [changes[0], changes[0]] }),
    /./,
    "duplicate changes are refused at the contract",
  );
  await assert.rejects(
    rpc("channel-members.apply", { targetRevision: await revision(), changes: [{ channel_id: TEAM, pubkey: ALICE, role: "owner" }] }),
    /./,
    "owner transfer is not a choice",
  );

  for (const [stderr, message] of [
    ["SECRET_RELAY_TEXT relay error 500", /Who is in them is unknown/],
    ["error: unrecognized subcommand 'channel-members'", /does not support People in channels/],
    ["query exceeded the exhaustive 1000-key bound", /too many members to read completely/],
  ]) {
    await update({ ...(await state()), failShow: stderr });
    await assert.rejects(rpc("channel-members.read", { targetRevision: await revision() }), (error) => {
      assert.match(error.message, message);
      assert.doesNotMatch(error.message, /SECRET_RELAY_TEXT/);
      return true;
    });
  }
});

test("gateway outcomes of an invite or change parse and are worded without relay text", () => {
  const result = (gateways) => contract.channelMemberResult.parse({
    channel_id: TEAM, pubkey: ALICE, requested: "member", confirmed: "member", ok: gateways.every(({ ok }) => ok), reason: null, gateways,
  });
  // Older CLIs print no gateways.
  assert.deepEqual(contract.channelMemberResult.parse({
    channel_id: TEAM, pubkey: ALICE, requested: "member", confirmed: "member", ok: true, reason: null,
  }).gateways, []);
  const skipped = result([
    { pubkey: GATEWAY, status: "unbound", ok: true },
    { pubkey: THEIRS, status: "expired", ok: true },
    { pubkey: null, status: "no_live_grant", ok: true },
  ]);
  const note = contract.gatewayNote(skipped.gateways, "Alice");
  assert.match(note, /named a gateway that does not name them back/);
  assert.match(note, /grant expired/);
  assert.doesNotMatch(note, /Retry/, "a skip is final, not a failure");
  const failed = result([{ pubkey: GATEWAY, status: "unavailable", ok: false }]);
  assert.match(contract.gatewayNote(failed.gateways, "Alice"), /could not be changed now.* Retry to finish/);
  assert.equal(contract.gatewayNote(result([{ pubkey: GATEWAY, status: "added", ok: true }]).gateways, "Alice"), "");
  assert.equal(contract.gatewayNote([{ pubkey: GATEWAY, status: "removed", ok: true }], "Alice"), "");
  const report = contract.channelInviteReport.parse({
    channel_id: TEAM, person: { pubkey: ALICE, status: "added", ok: true },
    gateways: [{ pubkey: GATEWAY, status: "added", ok: true }], no_live_grant: false, ok: true,
  });
  assert.equal(report.gateways[0].status, "added");
});

test("the people panel shows an agent's person allowlist read-only, from any member's view", () => {
  const data = snapshot();
  const raw = (agent_allowlists) => ({ ...data, channels: data.channels.map((channel) => ({ ...channel, agent_allowlists: channel.channel_id === TEAM ? agent_allowlists : null })) });
  const withLists = (agent_allowlists) => contract.channelMembersSnapshot.parse(raw(agent_allowlists));
  // Unknown or absent allowlists add nothing, so older CLIs read as before.
  assert.equal(contract.allowlistNote(withLists(null), TEAM), "");
  assert.equal(contract.allowlistNote(withLists([]), TEAM), "");
  assert.ok(!contract.sharedAgentsNote(withLists(null), TEAM, "#team").includes("restricted"));
  const note = contract.sharedAgentsNote(withLists([{ agent: THEIRS, people: [ALICE, BOT] }]), TEAM, "#team");
  assert.match(note, /One shared agent is restricted to listed people: Helper \(33333333\) \(the owner and 2 people\)\. The agent's owner changes this in Ghost Kitchen Setup\./);
  assert.equal(contract.channelMembersSnapshot.safeParse(raw([{ agent: THEIRS, people: Array(65).fill(ALICE) }])).success, false);
});

const PATH = /Credentials & API keys → Edit enrollment and credentials → Hosted channel permissions → Review permissions/;
const PATH_SHORT = /on your personal host open Ghost Kitchen Setup → Channels and agents → Review permissions/;
const SHARING = /Agents in channels\. Manage channel members does not enable it/;

test("hosted: a missing Manage channel members grant explains itself, stays unknown, and recovers on Refresh", async () => {
  const h = harness();
  await h.answer("read", { unavailable: "permission_missing" });
  let shown = render(h, { hosted: true });
  assert.equal(h.state().data, null, "the roster stays unknown");
  assert.equal(shown.select("Channel"), undefined);
  assert.match(shown.text, /does not include Manage channel members/);
  assert.ok(shown.text.length < 900, "collapsed missing-permission state is short");
  assert.match(shown.text, PATH_SHORT);
  assert.ok(shown.action("Refresh") && shown.action("Show details"), "remedy and Refresh are visible, detail is collapsed");
  assert.doesNotMatch(shown.text, /Advanced: the same form|Channel membership puts someone/);
  h.controller.toggleDetails();
  shown = render(h, { hosted: true });
  assert.ok(shown.action("Hide details"));
  // The permission is explained before the owner is told to save a change.
  const explained = shown.text.search(/lets this hosted daemon read who is in your channels, add community members as regular members, and remove regular members/);
  assert.ok(explained >= 0, "the permission explanation covers read, add and remove");
  assert.ok(explained < shown.text.search(PATH), "explained before the owner is told to save");
  assert.match(shown.text, PATH);
  assert.match(shown.text, /save only if you want the daemon to have it/);
  assert.match(shown.text, SHARING);
  assert.doesNotMatch(shown.text, /could not be read|retry/i, "not the generic retry");
  assert.doesNotMatch(shown.text, /Manage your own agents in Agents in channels/, "no pointer to a control this host lacks");
  assert.equal(h.state().notice, null);
  assert.equal(shown.action("Refresh").props.disabled, false);
  // After the owner grants it on the personal host, Refresh reads the roster.
  shown.action("Refresh").props.onPress();
  assert.equal(h.count("read"), 2);
  await h.answer("read", { snapshot: snapshot({ acting_as: "gateway", permissions: ["channel-members"] }), results: null });
  shown = render(h, { hosted: true });
  assert.equal(h.state().unavailable, null);
  assert.ok(shown.select("Channel"));
  assert.match(shown.text, SHARING);
  // The Agents and gateways card of a delegated roster names the personal host too.
  h.controller.selectChannel(TEAM);
  shown = render(h, { hosted: true });
  const card = shown.nodes.find(({ props }) => props.label === "Agents and gateways in #team");
  assert.ok(card, "the card renders for a channel with agents");
  assert.match(card.props.hint, /enrolled personal host under Manage channels and agents → Agents in channels/);
  assert.match(card.props.hint, /Manage channel members does not enable it/);
});

test("hosted: an inactive grant is not reported as a missing permission, and a transient failure keeps the generic retry", async () => {
  const h = harness();
  await h.answer("read", { unavailable: "delegation_inactive" });
  let shown = render(h, { hosted: true });
  assert.match(shown.text, /grant to this hosted daemon is not active/);
  assert.match(shown.text, /not a missing permission/);
  assert.match(shown.text, /Hosted daemon → Edit enrollment and credentials → Run setup\. Then come back here and press Refresh/);
  assert.doesNotMatch(shown.text, /Credentials & API keys|Hosted channel permissions|Review permissions/);
  assert.ok(shown.action("Refresh"));
  shown.action("Refresh").props.onPress();
  await h.fail("read");
  shown = render(h, { hosted: true });
  assert.equal(h.state().unavailable, null);
  assert.match(shown.text, /last read failed/);
  assert.match(shown.text, /Refresh to retry/);
  assert.doesNotMatch(shown.text, /does not include Manage channel members|Review permissions/);
  assert.ok(shown.action("Refresh"));
});

test("personal host: the roster view is unchanged and points to Agents in channels, not hosted-only controls", async () => {
  const h = harness();
  await h.answer("read", { snapshot: snapshot(), results: null });
  const shown = render(h);
  assert.match(shown.text, /Your own agents are managed in Agents in channels/);
  assert.doesNotMatch(shown.text, /Review permissions|enrolled personal host/);
  const hosted = harness();
  await hosted.answer("read", { snapshot: snapshot({ acting_as: "gateway", permissions: ["channel-members"] }), results: null });
  const hostedText = render(hosted, { hosted: true }).text;
  assert.match(hostedText, SHARING);
  assert.doesNotMatch(hostedText, /Your own agents are managed in Agents in channels/);
});

test("hosted: unavailable states are short, name the exact personal-host path, and separate the four access ideas", async () => {
  const h = harness();
  await h.answer("read", { unavailable: "permission_missing" });
  let shown = render(h, { hosted: true });
  assert.match(shown.text, /Missing permission/);
  assert.match(shown.text, /on your personal host open Ghost Kitchen Setup → Channels and agents → Review permissions/);
  assert.doesNotMatch(shown.text, /Advanced: the same form/);
  h.controller.toggleDetails();
  shown = render(h, { hosted: true });
  assert.match(shown.text, /Advanced: the same form is under Credentials & API keys/);
  assert.match(shown.text, /Channel membership puts someone in a channel.*Admin rights.*Who may invoke an agent/s);
  assert.ok(shown.action("Refresh"), "a refresh action is on screen");
  assert.match(shown.nodes.find(({ props }) => props.actionLabel === "Refresh").props.label, /After fixing this on your personal host/);
  h.controller.refresh();
  await h.answer("read", { unavailable: "delegation_inactive" });
  shown = render(h, { hosted: true });
  assert.match(shown.text, /Inactive delegation/);
  assert.match(shown.text, /Hosted daemon → Edit enrollment and credentials → Run setup\. Then come back here and press Refresh/);
  assert.doesNotMatch(shown.text, /Channels and agents → Review permissions/);
  assert.ok(shown.text.length < 1400, "no wall of text");
});
