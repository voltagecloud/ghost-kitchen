import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

// The team channel step, bundled with its real React and plugin SDK against
// named placeholders for Paseo's host UI, so the view is a plain tree.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");

const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect", "TextInput"];
const stubs = {
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};
const root = await mkdtemp(join(tmpdir(), "buzz-team-channel-test-"));
after(() => rm(root, { recursive: true, force: true }));
const view = await (async () => {
  const outfile = join(root, "client.mjs");
  await build({
    entryPoints: [fileURLToPath(new URL("./client/team-channel.tsx", import.meta.url))],
    outfile, bundle: true, platform: "node", format: "esm", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error",
    plugins: [{ name: "host-ui", setup(builder) {
      builder.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, ({ path }) => ({ path, namespace: "host" }));
      builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
    } }],
  });
  return import(pathToFileURL(outfile).href);
})();

const MINE = "11111111-1111-4111-8111-111111111111";
const ENG = "22222222-2222-4222-8222-222222222222";
const OPS = "33333333-3333-4333-8333-333333333333";
const channel = (channel_id, name, people) => ({ channel_id, name, solo: people === 0, people });
const workspace = (channel, slug = "mine") => ({ slug, channel, directory: slug });

function render(props) {
  const expand = (node) => {
    if (Array.isArray(node)) return node.flatMap(expand);
    if (node == null || typeof node === "boolean") return [];
    if (typeof node !== "object") return [String(node)];
    if (typeof node.type === "function") return expand(node.type(node.props));
    if (node.type === Symbol.for("react.fragment")) return expand(node.props.children);
    return [{ type: node.type, props: node.props, children: expand(node.props.children) }];
  };
  const nodes = [];
  const walk = (list) => list.forEach((node) => { if (typeof node === "object") { nodes.push(node); walk(node.children); } });
  walk(expand(view.TeamChannel(props)));
  return {
    nodes,
    text: nodes.map(({ props }) => [props.title, props.label, props.hint].filter(Boolean).join(" ")).join("\n"),
    actions: nodes.filter(({ type }) => type === "SettingsAction"),
  };
}

test("the step waits for your first workspace, then offers each channel you share with teammates", () => {
  const channels = [channel(MINE, "dev-ada", 0), channel(ENG, "engineering", 3), channel(OPS, "ops", 1)];
  assert.deepEqual(view.teamChannelStep(channels, []), { kind: "hidden" }, "nothing before your own channel works");
  const step = view.teamChannelStep(channels, [workspace(MINE)]);
  assert.equal(step.kind, "offer");
  assert.deepEqual(step.channels.map(({ channel_id }) => channel_id), [ENG, OPS]);
  // A channel that already has a workspace of yours is not offered again.
  assert.deepEqual(view.teamChannelStep(channels, [workspace(MINE), workspace(ENG, "eng")]).channels.map(({ channel_id }) => channel_id), [OPS]);
  assert.deepEqual(view.teamChannelStep(channels, [workspace(MINE), workspace(ENG, "eng"), workspace(OPS, "ops")]), { kind: "hidden" });

  const requests = [];
  const shown = render({ channels, workspaces: [workspace(MINE)], disabled: false, onSetUp: (...args) => requests.push(args) });
  assert.match(shown.text, /^Set up your team channel/);
  assert.match(shown.text, /You have a workspace\. Next, add one for a channel you share with teammates/);
  assert.match(shown.text, /Agents you add there start private: only you can invoke them, and your other agents cannot hand them work there\. Turn on Share the agents you add, or share one later in Agents in channels, and your teammates in that channel can invoke it and its configured tools\./);
  assert.deepEqual(shown.actions.map(({ props }) => props.actionLabel), ["Set up #engineering", "Set up #ops"]);
  assert.equal(shown.actions[0].props.label, "#engineering: you and 3 other people, and no workspace of yours yet");
  assert.equal(shown.actions[1].props.label, "#ops: you and 1 other person, and no workspace of yours yet");
  shown.actions[0].props.onPress();
  // The workspace name starts from the channel's name, as First workspace does.
  assert.deepEqual(requests, [[ENG, "engineering"]]);
  assert.equal(render({ channels, workspaces: [workspace(MINE)], disabled: true, onSetUp: () => {} }).actions[0].props.disabled, true);
});

test("without a shared channel the step says who adds you and offers nothing; unknown is never none", () => {
  const solo = [channel(MINE, "dev-ada", 0)];
  assert.deepEqual(view.teamChannelStep(solo, [workspace(MINE)]), { kind: "none" });
  let shown = render({ channels: solo, workspaces: [workspace(MINE)], disabled: false, onSetUp: () => assert.fail("nothing to press") });
  assert.equal(shown.actions.length, 0);
  assert.match(shown.text, /You are not in a channel with teammates yet\. A channel admin adds you from People in channels in their Ghost Kitchen Setup\. Then choose Refresh Ghost Kitchen access and channels/);

  const unknown = [channel(MINE, "dev-ada", 0), { channel_id: ENG, name: "engineering", solo: null, people: null }];
  assert.deepEqual(view.teamChannelStep(unknown, [workspace(MINE)]), { kind: "unknown" });
  shown = render({ channels: unknown, workspaces: [workspace(MINE)], disabled: false, onSetUp: () => {} });
  assert.equal(shown.actions.length, 0);
  assert.match(shown.text, /Whether you share a channel with teammates: unknown\./);
  // A known shared channel is still offered when another channel is unknown.
  assert.equal(view.teamChannelStep([...unknown, channel(OPS, "ops", 2)], [workspace(MINE)]).kind, "offer");
});

test("channels with the same name stay distinct by ID", () => {
  const channels = [channel(MINE, "dev-ada", 0), channel(ENG, "team", 2), channel(OPS, "team", 2)];
  const labels = render({ channels, workspaces: [workspace(MINE)], disabled: false, onSetUp: () => {} }).actions.map(({ props }) => props.actionLabel);
  assert.deepEqual(labels, [`Set up #team (${ENG})`, `Set up #team (${OPS})`]);
  assert.equal(new Set(labels).size, labels.length);
});
