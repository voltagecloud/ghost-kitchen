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
// The client modules are bundled with real React and Zod; Paseo's host UI
// components are named placeholders, so the hook-free views return element
// trees this test inspects and presses.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");

const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect", "TextInput"];
const stubs = {
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};
const root = await mkdtemp(join(tmpdir(), "buzz-workspaces-test-"));
after(() => rm(root, { recursive: true, force: true }));
const hostUi = { name: "host-ui", setup(builder) {
  builder.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, ({ path }) => ({ path, namespace: "host" }));
  builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
} };
const bundle = async (entry, name) => {
  const outfile = join(root, name);
  await build({
    entryPoints: [fileURLToPath(new URL(entry, import.meta.url))],
    outfile, bundle: true, platform: "node", format: "esm", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error", plugins: [hostUi],
  });
  return import(pathToFileURL(outfile).href);
};
const rules = await bundle("./shared/workspaces.ts", "shared.mjs");
const server = await bundle("./server/workspaces.ts", "server.mjs");
const view = await bundle("./client/workspaces.tsx", "client.mjs");
const form = await bundle("./client/workspace-form.tsx", "form.mjs");

const OWNER = "f".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";
const OPS = "22222222-2222-4222-8222-222222222222";
const record = (slug, channel, sources = [], patch = {}) => ({ owner: OWNER, slug, name: slug, channel, sources, directory: slug, created_at: 1, ...patch });
const channels = [{ channel_id: TEAM, name: "team" }, { channel_id: OPS, name: "ops" }];
const flush = () => new Promise((resolve) => setImmediate(resolve));

test("naming and source rules match the shared CLI fixture", async () => {
  const cases = JSON.parse(await readFile(new URL("../../test-fixtures/paseo-workspace-rules.json", import.meta.url), "utf8"));
  for (const { name, slug } of cases.names) assert.equal(rules.deriveSlug(name), slug, `derived slug of ${JSON.stringify(name)}`);
  for (const { slug, literal } of cases.slugs) assert.equal(rules.literalSlug(slug), literal, `literal slug ${JSON.stringify(slug)}`);
  for (const { source, error } of cases.sources) assert.equal(rules.sourceError(source), error, `source ${source}`);
  assert.deepEqual(rules.capReasons, cases.capReasons, "the cap reasons read from workspace list stderr");
});

test("creation refuses bad names, collisions and the daemon caps before any write", () => {
  const input = (name, sources = [], channel = TEAM) => ({ name, sources, channel });
  assert.equal(rules.createRefusal(input("Payments Review"), []), null);
  assert.match(rules.createRefusal(input("  "), []), /Enter a workspace name/);
  assert.match(rules.createRefusal(input("運用"), []), /no letters a to z or digits/);
  assert.match(rules.createRefusal(input("é".repeat(129)), []), /at most 256 bytes/);
  assert.equal(rules.createRefusal(input("é".repeat(128)), []), "This name has no letters a to z or digits, so it cannot become a directory name. Add some.");
  // The same slug for the same channel is a retry; for another channel it collides.
  assert.equal(rules.createRefusal(input("Team"), [record("team", TEAM)]), null);
  assert.match(rules.createRefusal(input("Team"), [record("team", OPS)]), /already have a workspace named team for another channel/);
  assert.match(rules.createRefusal(input("x", ["http://github.com/o/r"]), []), /source must be https/);
  const seventeen = Array.from({ length: 17 }, (_, i) => `https://github.com/o/r${i}`);
  assert.match(rules.createRefusal(input("x", seventeen), []), /at most 16 source repositories/);
  const full = Array.from({ length: 32 }, (_, i) => record(`w${i}`, TEAM));
  assert.equal(rules.createRefusal(input("x"), full), rules.capMessage);
  // A retry of an existing slug is not a new workspace, so the cap does not apply.
  assert.equal(rules.createRefusal(input("w3"), full), null);
  const sources = (from, count) => Array.from({ length: count }, (_, i) => `https://github.com/o/r${from + i}`);
  const wide = [record("a", TEAM, sources(0, 16)), record("b", TEAM, sources(16, 16)), record("c", TEAM, sources(32, 16)), record("d", TEAM, sources(48, 15))];
  assert.equal(rules.createRefusal(input("e", sources(0, 4).concat(sources(63, 1))), wide), null);
  assert.equal(rules.createRefusal(input("e", sources(63, 2)), wide), rules.sourceCapMessage);
});

test("typed sources split on lines and spaces, collapse duplicates and report the first problem", () => {
  assert.deepEqual(rules.parseSources(" https://github.com/o/a\n\nhttps://github.com/o/b https://github.com/o/a "), {
    sources: ["https://github.com/o/a", "https://github.com/o/b"], error: null,
  });
  assert.equal(rules.parseSources("https://github.com/o/a\ngithub.com/o/b").error, "github.com/o/b: source must be https://github.com/<owner>/<repo>");
  assert.deepEqual(rules.parseSources(""), { sources: [], error: null });
});

test("CLI refusals map to fixed words and never pass relay text through", () => {
  const stderr = (message) => `Warning: workspace metadata is community-readable.\n${JSON.stringify({ error: "user_error", message: `${message} SECRET_RELAY_TEXT` })}`;
  const table = [
    ['workspace "x" already exists with different metadata; use workspace update', /already uses this directory name with different settings/],
    ["project is not a marked Paseo workspace", /other Ghost Kitchen projects already uses this directory name/],
    ["workspace slug must match ^[a-z0-9][a-z0-9._-]{0,63}$", /must match/],
    ["source must be https://github.com/<owner>/<repo>", /refused a source: source must be https/],
    ["at most 16 sources per workspace", /refused a source: at most 16/],
    ["channel must be an unarchived stream or forum", /unarchived stream or forum/],
    ["workspace changed concurrently; reread and retry", /changed while Ghost Kitchen saved it/],
    ["workspace survived deletion; reread and retry", /changed while Ghost Kitchen saved it/],
    ["workspace writes require the owner's direct signing key", /owner identity, not a delegated key/],
  ];
  for (const [message, expected] of table) {
    const mapped = server.workspaceRefusal(stderr(message));
    assert.match(mapped, expected, message);
    assert.doesNotMatch(mapped, /SECRET_RELAY_TEXT/);
  }
  assert.match(server.workspaceRefusal('{"error":"not_found","message":"workspace \\"x\\" not found"}'), /no longer exists/);
  assert.equal(server.workspaceRefusal("relay error 500 SECRET_RELAY_TEXT"), null);
});

test("the default name comes from the channel only when it yields a free slug, never from its ID", () => {
  assert.equal(form.defaultWorkspaceName("Payments Review", []), "Payments Review");
  assert.equal(form.defaultWorkspaceName("運用", []), "");
  assert.equal(form.defaultWorkspaceName("team", [record("team", OPS)]), "");
  assert.equal(form.defaultWorkspaceName(TEAM, []), TEAM, "a channel named like a UUID keeps its own name");
  const plan = form.planNewWorkspace("Team", "", TEAM, [record("team", TEAM)]);
  assert.equal(plan.existing.slug, "team", "a name this channel already uses reuses that workspace");
  assert.equal(plan.refusal, null);
  const fresh = form.planNewWorkspace("Payments Review", "https://github.com/o/r", TEAM, []);
  assert.deepEqual([fresh.slug, fresh.sources, fresh.existing, fresh.refusal], ["payments-review", ["https://github.com/o/r"], undefined, null]);
});

// Expand hook-free function components and fragments into plain nodes.
function nodesOf(element) {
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
    action: (actionLabel, label) => nodes.find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel && (!label || props.label === label)),
  };
}

test("First workspace keeps creating until the list shows the new workspace", () => {
  const plan = form.planNewWorkspace("Payments Review", "https://github.com/o/r", TEAM, [record("team", TEAM)]);
  const matching = [record("team", TEAM)];
  assert.deepEqual(form.chooseWorkspace([], "", plan), { creating: true, selected: undefined });
  assert.equal(form.chooseWorkspace(matching, "", plan).selected.slug, "team", "a channel's newest workspace is reused by default");
  assert.equal(form.chooseWorkspace(matching, form.newWorkspace, plan).creating, true);
  // After Prepare workspace starts, the chosen slug is not listed yet: running, or failed.
  assert.deepEqual(form.chooseWorkspace(matching, "payments-review", plan), { creating: true, selected: undefined });
  const listedNow = [record("payments-review", TEAM), ...matching];
  assert.deepEqual(form.chooseWorkspace(listedNow, "payments-review", plan), { creating: false, selected: listedNow[0] });
});

test("the new-workspace fields show the label and directory and say who can read the name", () => {
  const plan = form.planNewWorkspace("Payments Review", "", TEAM, []);
  const shown = nodesOf(form.NewWorkspaceFields({ formKey: "k", initialName: "Payments Review", plan, sourceText: "", disabled: false, onName() {}, onSources() {} }));
  assert.match(shown.text, /shows this workspace in Paseo under the name you type, in the directory payments-review\. You can rename it later in Workspaces; the directory cannot change/);
  assert.match(shown.text, /Everyone in this Ghost Kitchen community can read a workspace's name, channel ID and source repository names/);
  const input = shown.nodes.find(({ type }) => type === "SettingsInput");
  assert.equal(input.props.label, "Workspace name");
  assert.ok(shown.nodes.find(({ type }) => type === "TextInput").props.accessibilityLabel);
  const refused = form.planNewWorkspace("Team", "", TEAM, [record("team", OPS)]);
  const error = nodesOf(form.NewWorkspaceFields({ formKey: "k", initialName: "Team", plan: refused, sourceText: "", disabled: false, onName() {}, onSources() {} }));
  assert.match(error.text, /another channel/);
  // An empty name disables creation without showing an error.
  const empty = form.planNewWorkspace("", "", TEAM, []);
  assert.match(empty.refusal, /Enter a workspace name/);
  const prompt = nodesOf(form.NewWorkspaceFields({ formKey: "k", initialName: "", plan: empty, sourceText: "", disabled: false, onName() {}, onSources() {} }));
  assert.ok(prompt.nodes.every(({ props }) => !props.error));
});

function harness(props = {}) {
  const calls = [];
  const call = (method) => (input) => {
    let resolve, reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    calls.push({ method, input, resolve, reject });
    return promise;
  };
  const current = { targetRevision: "target-1", blocked: false, job: null, ...props };
  const controller = view.startWorkspaces({ read: call("read"), sources: call("sources"), rename: call("rename"), remove: call("remove") }, current);
  const configure = (patch = {}) => { Object.assign(current, patch); controller.configure({ ...current }); };
  const last = (method) => calls.findLast((entry) => entry.method === method);
  const count = (method) => calls.filter((entry) => entry.method === method).length;
  const answer = async (method, value) => { last(method).resolve(value); await flush(); };
  const fail = async (method, message = "refused") => { last(method).reject(new Error(message)); await flush(); };
  const state = () => controller.getSnapshot();
  const render = () => nodesOf(view.WorkspacesView({ snapshot: state(), controller, channels }));
  return { controller, calls, configure, last, count, answer, fail, state, render };
}
const listed = (...workspaces) => ({ workspaces, capped: false, onArchivedChannels: [] });

test("a failed read shows unknown rather than an empty list, and reads wait for running jobs", async () => {
  const h = harness({ blocked: true });
  assert.equal(h.count("read"), 0);
  h.configure({ blocked: false });
  assert.equal(h.count("read"), 1);
  await h.fail("read");
  assert.equal(h.state().data, null);
  const shown = h.render();
  assert.match(shown.text, /Workspaces: unknown/);
  assert.doesNotMatch(shown.text, /no workspaces yet/);
  h.controller.refresh();
  await h.answer("read", listed());
  assert.match(h.render().text, /no workspaces yet/);
});

test("each workspace shows its label, directory, channel and sources, and every finished setup job re-reads", async () => {
  const h = harness();
  await h.answer("read", listed(record("payments-review", TEAM, ["https://github.com/o/r"], { name: "Payments \u202EReview" }), record("x", "33333333-3333-4333-8333-333333333333")));
  const shown = h.render();
  assert.ok(shown.nodes.some(({ type, props }) => type === "SettingsRow" && props.label === "Payments Review" && props.hint === "Directory payments-review. Channel #team. Sources: https://github.com/o/r."), "the label as Paseo shows it");
  assert.ok(shown.nodes.some(({ type, props }) => type === "SettingsRow" && props.label === "x" && /^Directory x\. /.test(props.hint)));
  assert.match(shown.text, /Rename changes that name; the directory comes from the name the workspace was created with and never changes/);
  assert.match(shown.text, /A label edited in Paseo stays/);
  assert.match(shown.text, /leaves that label alone, and Rename here no longer changes it\. To hand it back, rename the workspace here to the label Paseo shows/);
  assert.doesNotMatch(shown.text, /Open project settings/);
  assert.match(shown.text, /Channel channel 33333333-3333-4333-8333-333333333333\. Sources: none/);
  assert.match(shown.text, /about once a minute/);
  h.configure({ job: { phase: "running", message: "Preparing the workspace…", serial: 1 }, blocked: true });
  h.configure({ job: { phase: "done", message: "Workspace ready", serial: 2 }, blocked: false });
  assert.equal(h.count("read"), 2, "Prepare workspace can create a workspace");
  await h.answer("read", listed(record("x", TEAM)));
  h.configure({ job: { phase: "done", message: "Workspace ready", serial: 2 } });
  assert.equal(h.count("read"), 2, "the same job state is not a new end");
  // The next job ran and ended between two polls with the same words.
  h.configure({ job: { phase: "done", message: "Workspace ready", serial: 4 } });
  assert.equal(h.count("read"), 3, "its end still re-reads");
});

test("sources are replaced, cleared, or left alone, and every write re-reads the relay", async () => {
  const h = harness();
  await h.answer("read", listed(record("team", TEAM, ["https://github.com/o/a"])));
  h.controller.editSources("team");
  assert.equal(h.state().editing.text, "https://github.com/o/a");
  h.controller.setText("https://github.com/o/a");
  h.controller.saveSources();
  assert.equal(h.count("sources"), 0, "an unchanged list writes nothing");
  assert.match(h.state().notice.message, /unchanged/);
  h.controller.editSources("team");
  h.controller.setText("github.com/o/b");
  assert.match(h.render().text, /source must be https/);
  h.controller.saveSources();
  assert.equal(h.count("sources"), 0, "an invalid list writes nothing");
  h.controller.setText("https://github.com/o/b\nhttps://github.com/o/b https://github.com/o/c");
  h.controller.saveSources();
  assert.deepEqual(h.last("sources").input, { targetRevision: "target-1", slug: "team", sources: ["https://github.com/o/b", "https://github.com/o/c"] });
  assert.equal(h.render().action("Save sources").props.disabled, true, "no second write while one runs");
  await h.answer("sources", { done: true });
  assert.equal(h.state().editing, null);
  assert.match(h.state().notice.message, /within about two minutes/);
  assert.equal(h.count("read"), 2);
  await h.answer("read", listed(record("team", TEAM, ["https://github.com/o/b", "https://github.com/o/c"])));
  h.controller.editSources("team");
  h.render().action("Clear sources").props.onPress();
  assert.deepEqual(h.last("sources").input.sources, []);
  await h.fail("sources", "The Ghost Kitchen CLI refused a source: at most 16 sources per workspace.");
  assert.equal(h.state().notice.error, true);
  assert.match(h.render().text, /refused a source/);
  assert.equal(h.count("read"), 3, "a failed write still re-reads, since its outcome may be uncertain");
});

test("new names are cleaned as the hosted daemon cleans labels, and refused when nothing visible remains", async () => {
  const shared = JSON.parse(await readFile(new URL("../../test-fixtures/paseo-label-rules.json", import.meta.url), "utf8"));
  for (const { name, label } of shared.cases) assert.equal(rules.paseoLabel(name), label, JSON.stringify(name));
  assert.equal(rules.renameRefusal("Payments"), null);
  assert.match(rules.renameRefusal("   "), /Enter a workspace name/);
  assert.match(rules.renameRefusal("\u200B\u202E"), /no visible characters/);
  assert.match(rules.renameRefusal("\u00E9".repeat(129)), /at most 256 bytes/);
  assert.equal(rules.renameRefusal("運用"), null, "a name needs no letters a to z; only the directory did");
  assert.match(rules.renameRefusal(`Pay${String.fromCharCode(0)}ments`), /cannot contain a NUL character/, "a NUL would fail the CLI spawn");
});

test("renaming asks for the new name, says where and when it shows, and re-reads the relay", async () => {
  const h = harness();
  await h.answer("read", listed(record("team", TEAM, [], { name: "Team" }), record("ops", OPS)));
  h.render().action("Rename", "Rename team").props.onPress();
  assert.deepEqual(h.state().renaming, { slug: "team", text: "Team" });
  let shown = h.render();
  const input = shown.nodes.find(({ type }) => type === "SettingsInput");
  assert.equal(input.props.label, "New name for team");
  assert.equal(input.props.initialValue, "Team");
  assert.match(input.props.hint, /reads your workspaces about once a minute, then shows the new name as this workspace's label in Paseo, up to 64 characters/);
  assert.match(input.props.hint, /Open Paseo apps show the new label without a reload/);
  assert.match(input.props.hint, /The directory and slug stay team, and its channel, sessions and threads do not change/);
  assert.match(input.props.hint, /A label you edited yourself in Paseo is left alone/);
  assert.match(input.props.hint, /Everyone in this Ghost Kitchen community can read a workspace's name/);
  // The same name writes nothing; an empty or invisible one is refused before any write.
  h.controller.saveName();
  assert.equal(h.count("rename"), 0);
  assert.match(h.state().notice.message, /The name of team is unchanged/);
  h.controller.rename("team");
  input.props.onChangeText("   ");
  assert.equal(h.render().action("Save name").props.disabled, true);
  assert.ok(h.render().nodes.every(({ props }) => !props.error), "an empty field shows no error");
  h.controller.setName("\u200B");
  assert.match(h.render().text, /no visible characters/);
  h.controller.saveName();
  assert.equal(h.count("rename"), 0);
  // A name longer than the label says what Paseo shows.
  h.controller.setName("\u00E9".repeat(70));
  assert.match(h.render().text, new RegExp(`Paseo will show “\u00E9{64}”`));
  h.controller.setName("  Payments Team  ");
  assert.doesNotMatch(h.render().text, /Paseo will show/);
  h.render().action("Save name", "Rename team to the name above").props.onPress();
  assert.deepEqual(h.last("rename").input, { targetRevision: "target-1", slug: "team", name: "Payments Team" });
  assert.equal(h.render().action("Save name").props.disabled, true, "no second write while one runs");
  await h.answer("rename", { done: true });
  assert.equal(h.state().renaming, null);
  assert.match(h.state().notice.message, /Renamed team to “Payments Team”\. Your hosted daemon shows the new label within about a minute, unless the label was edited in Paseo/);
  assert.equal(h.count("read"), 2);
  await h.answer("read", listed(record("team", TEAM, [], { name: "Payments Team" }), record("ops", OPS)));
  assert.ok(h.render().nodes.some(({ type, props }) => type === "SettingsRow" && props.label === "Payments Team"));
  // A refusal is shown in fixed words and still re-reads; Cancel and a vanished workspace end the rename.
  h.controller.rename("ops");
  h.controller.setName("Operations");
  h.controller.saveName();
  await h.fail("rename", "This workspace no longer exists. Refresh Workspaces.");
  assert.match(h.render().text, /no longer exists/);
  assert.equal(h.count("read"), 3);
  await h.answer("read", listed(record("team", TEAM, [], { name: "Payments Team" })));
  assert.equal(h.state().renaming, null, "the renamed workspace is gone");
  h.controller.rename("team");
  h.render().action("Cancel", "Keep the current name of team").props.onPress();
  assert.equal(h.state().renaming, null);
  // Rename, source edits and deletion exclude each other.
  h.controller.rename("team");
  h.controller.editSources("team");
  assert.equal(h.state().renaming, null);
  h.controller.rename("team");
  h.controller.askDelete("team");
  assert.equal(h.state().renaming, null);
  h.controller.rename("team");
  h.configure({ targetRevision: "target-2" });
  assert.equal(h.state().renaming, null, "a target change drops the rename");
});

test("deleting asks first, names the workspace, and says what it keeps", async () => {
  const h = harness();
  await h.answer("read", listed(record("team", TEAM), record("ops", OPS)));
  h.render().action("Delete…", "Delete team").props.onPress();
  const shown = h.render();
  const text = shown.text;
  assert.match(text, /Delete team\?/);
  assert.match(text, /deletes the Ghost Kitchen workspace record team/);
  assert.match(text, /does not delete #team or its threads/);
  assert.match(text, /keeps every channel membership/);
  assert.match(text, /new sessions in team are refused and post nothing/);
  assert.match(text, /already has a thread keeps replying in that thread/);
  assert.match(text, /empty team directory stays on the hosted daemon as a retired workspace, still in its Paseo project list/);
  assert.match(text, /only when it keeps more than 32/);
  assert.equal(h.count("remove"), 0);
  shown.action("Keep workspace").props.onPress();
  assert.equal(h.state().confirming, null);
  h.controller.askDelete("team");
  h.render().action("Delete workspace").props.onPress();
  assert.deepEqual(h.last("remove").input, { targetRevision: "target-1", slug: "team" });
  await h.answer("remove", { done: true });
  assert.match(h.state().notice.message, /Deleted team\. Its channel and memberships are unchanged/);
  await h.answer("read", listed(record("ops", OPS)));
  assert.doesNotMatch(h.render().text, /^team$/m);
});

test("a target change drops edits and fences late results", async () => {
  const h = harness();
  await h.answer("read", listed(record("team", TEAM)));
  h.controller.editSources("team");
  h.controller.setText("https://github.com/o/z");
  h.controller.saveSources();
  h.configure({ targetRevision: "target-2" });
  await h.answer("sources", { done: true });
  assert.equal(h.state().editing, null);
  assert.equal(h.state().notice, null, "the old target's result is not shown");
  assert.equal(h.last("read").input.targetRevision, "target-2");
});

test("the cap and hidden-workspace notices appear, and every action has its own label", async () => {
  const h = harness();
  const full = Array.from({ length: 32 }, (_, i) => record(`w${i}`, TEAM));
  await h.answer("read", { workspaces: full, capped: true, onArchivedChannels: [] });
  h.controller.editSources("w0");
  h.controller.askDelete("w1");
  h.controller.editSources("w2");
  h.controller.rename("w3");
  const shown = h.render();
  assert.match(shown.text, /You have 32 workspaces, the most your hosted daemon uses/);
  assert.match(shown.text, /does not use them and they are not listed here/);
  const labels = shown.nodes.filter(({ type }) => type === "SettingsAction").map(({ props }) => props.label);
  assert.equal(new Set(labels).size, labels.length, labels.join(" | "));
  for (const { type, props } of shown.nodes) {
    if (type === "SettingsAction") assert.ok(props.actionLabel);
    if (type === "TextInput") assert.ok(props.accessibilityLabel);
    if (type === "SettingsInput") assert.ok(props.label);
  }
  assert.ok(shown.nodes.some(({ type }) => type === "SettingsInput"), "the rename field is part of the check");
});

test("workspaces on archived channels stay in view, read-only, with their channel's name", async () => {
  const h = harness();
  await h.answer("read", { workspaces: [], capped: false, onArchivedChannels: [{ ...record("old", OPS, ["https://github.com/o/a"]), channel_name: "old-team" }] });
  const shown = h.render();
  assert.match(shown.text, /None of your workspaces is active: each is on an archived channel/);
  assert.doesNotMatch(shown.text, /You have no workspaces yet/);
  assert.match(shown.text, /On archived channels/);
  assert.match(shown.text, /old Channel #old-team, archived\. Sources: https:\/\/github\.com\/o\/a\./);
  assert.ok(!shown.nodes.some(({ props }) => props.actionLabel === "Rename"), "no rename for a retired workspace");
  assert.match(shown.text, /the daemon uses the workspace again on its next poll/);
  assert.match(shown.text, /run buzz paseo workspace delete --slug with its name/);
  assert.ok(!shown.nodes.some(({ type, props }) => type === "SettingsAction" && /\bold\b/.test(props.label)), "no edit or delete for a retired workspace");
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

// The bundled `bin/buzz`: records each call and answers from a JSON state file.
function fixture() {
  const assert = require("node:assert/strict");
  const fs = require("node:fs");
  const [format, json, command, action, ...rest] = process.argv.slice(2);
  assert.deepEqual([format, json], ["--format", "json"]);
  assert.match(process.env.BUZZ_PRIVATE_KEY, /^[a-f0-9]{64}$/);
  const path = process.env.FIXTURE;
  const state = JSON.parse(fs.readFileSync(path));
  const flag = (name) => rest.find((arg) => arg.startsWith(`--${name}=`))?.slice(name.length + 3);
  const print = (value) => console.log(JSON.stringify(value));
  const save = () => fs.writeFileSync(path, JSON.stringify(state));
  const hold = (ms) => { if (ms) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };
  const refuse = () => {
    if (!state.refuse) return;
    console.error(JSON.stringify({ error: "conflict", message: `${state.refuse} SECRET_RELAY_TEXT` }));
    process.exit(5);
  };
  // The CLI derives the owner public key locally (`buzz paseo identity`).
  if (command === "paseo" && action === "identity") { const ecdh = require("node:crypto").createECDH("secp256k1"); ecdh.setPrivateKey(process.env.BUZZ_PRIVATE_KEY, "hex"); print({ pubkey: ecdh.getPublicKey("hex", "compressed").slice(2) }); process.exit(0); }
  if (command === "paseo" && action === "workspace") { state.calls = [...(state.calls ?? []), rest]; save(); }
  if (command === "paseo" && action === "onboarding") print({ channels: state.channels, agents: [], gateway_admitted: true });
  else if (action === "profile") print({ stored: !!state.gateway, gateway_pubkey: state.gateway ?? null, github_login: null, git_name: null, git_email: null, github_token: null, git_signing_key: null, via_profile: null, op_token: null, codex_login: null, models: null });
  else if (action === "setup") {
    state.gateway = "d".repeat(64);
    save();
    print({ gateway_pubkey: state.gateway, channels: { admitted: true } });
  }
  else if (action === "workspace" && rest[0] === "list") {
    hold(state.holdList);
    if (state.failList) { console.error("SECRET_RELAY_TEXT relay error 500"); process.exit(2); }
    if (state.capped) console.error('workspace "older": 32 workspace cap');
    // Ghost Kitchen Setup reads both halves; the daemon reads the plain list.
    if (rest.includes("--with-archived")) print({ workspaces: state.workspaces, on_archived_channels: state.archived ?? [] });
    else print(state.workspaces);
  } else if (action === "workspace" && rest[0] === "create") {
    refuse();
    const sources = rest.filter((arg) => arg.startsWith("--source=")).map((arg) => arg.slice(9)).sort();
    state.workspaces.unshift({ owner: "f".repeat(64), slug: flag("slug"), name: flag("name"), channel: flag("channel"), sources, directory: flag("slug"), created_at: 2 });
    save();
    print({ accepted: true, slug: flag("slug") });
  } else if (action === "workspace" && rest[0] === "prepare") {
    const workspace = state.workspaces.find(({ slug }) => slug === flag("slug"));
    print({ slug: workspace.slug, channel: workspace.channel, directory: workspace.directory });
  } else if (action === "workspace" && rest[0] === "update") {
    refuse();
    const workspace = state.workspaces.find(({ slug }) => slug === flag("slug"));
    if (!workspace) { console.error('{"error":"not_found","message":"workspace not found"}'); process.exit(1); }
    if (flag("name") !== undefined) workspace.name = flag("name");
    if (rest.includes("--clear-sources") || rest.some((arg) => arg.startsWith("--source=")))
      workspace.sources = rest.includes("--clear-sources") ? [] : rest.filter((arg) => arg.startsWith("--source=")).map((arg) => arg.slice(9)).sort();
    save();
    print({ accepted: true });
  } else if (action === "workspace" && rest[0] === "delete") {
    refuse();
    state.workspaces = state.workspaces.filter(({ slug }) => slug !== flag("slug"));
    save();
    print({ accepted: true });
  } else assert.fail("Unexpected Ghost Kitchen command " + [command, action, ...rest].join(" "));
}

test("installed plugin creates, lists, edits and deletes workspaces through the owner CLI", { timeout: 120_000 }, async (t) => {
  const { createHostClient } = await import(load.resolve("@getpaseo/client/node"));
  const paseocli = join(prefix, "node_modules", ".bin", "paseo");
  const exec = promisify(execFile);
  const home = await mkdtemp(join(tmpdir(), "buzz-workspaces-"));
  const statePath = join(home, "fixture.json");
  const state = () => readFile(statePath, "utf8").then(JSON.parse);
  const patch = async (value) => writeFile(statePath, JSON.stringify({ ...(await state()), ...value }));
  await writeFile(statePath, JSON.stringify({ channels, workspaces: [record("team", TEAM, ["https://github.com/o/a"]), record("ops", OPS)] }));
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
  const client = createHostClient(host, { clientId: "buzz-workspaces-test", clientType: "cli" });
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
  assert.ok(clientBundle.includes("Workspaces"));
  const rpc = (method, input = {}) => client.invokePluginRpc("buzz-setup", "setup." + method, input);
  const revision = async () => (await rpc("status")).targetRevision;
  const hostConfig = await client.invokePluginRpc("buzz-setup", "settings.buzz-host.read", {});
  await client.invokePluginRpc("buzz-setup", "settings.buzz-host.write", {
    revision: hostConfig.revision,
    values: { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: pluginDir },
  });
  await rpc("identity");
  await assert.rejects(rpc("workspaces.read", { targetRevision: await revision() }), /Check your owner identity and Ghost Kitchen access/);
  assert.equal((await rpc("access")).admission, "admitted");
  const target = await revision();
  await assert.rejects(rpc("workspaces.read", { targetRevision: "stale" }), /Ghost Kitchen connection changed/);
  const calls = async () => (await state()).calls ?? [];
  const lastCall = async () => (await calls()).at(-1);

  const read = await rpc("workspaces.read", { targetRevision: target });
  assert.deepEqual(read, { workspaces: [record("team", TEAM, ["https://github.com/o/a"]), record("ops", OPS)].map(({ owner, ...rest }) => rest), capped: false, onArchivedChannels: [] });

  // Replace, deduplicated; then clear.
  await rpc("workspaces.sources", { targetRevision: target, slug: "team", sources: ["https://github.com/o/b", "https://github.com/o/b", "https://github.com/o/c"] });
  assert.deepEqual(await lastCall(), ["update", "--slug=team", "--source=https://github.com/o/b", "--source=https://github.com/o/c"]);
  await rpc("workspaces.sources", { targetRevision: target, slug: "team", sources: [] });
  assert.deepEqual(await lastCall(), ["update", "--slug=team", "--clear-sources"]);
  assert.deepEqual((await state()).workspaces[0].sources, []);

  // A rename writes only the name tag, after a fresh list shows the workspace; the sources stay.
  await rpc("workspaces.rename", { targetRevision: target, slug: "team", name: "  -Payments Team  " });
  assert.deepEqual((await calls()).slice(-2), [["list", "--with-archived"], ["update", "--slug=team", "--name=-Payments Team"]]);
  assert.deepEqual((await state()).workspaces[0], { ...record("team", TEAM), name: "-Payments Team" });
  const beforeRename = (await calls()).length;
  await assert.rejects(rpc("workspaces.rename", { targetRevision: target, slug: "team", name: "\u200B" }), /no visible characters/);
  assert.equal((await calls()).length, beforeRename, "no CLI call for an invisible name");
  await assert.rejects(rpc("workspaces.rename", { targetRevision: target, slug: "team", name: `A${String.fromCharCode(0)}B` }), /cannot contain a NUL character/);
  assert.equal((await calls()).length, beforeRename, "no CLI call for a NUL");
  await assert.rejects(rpc("workspaces.rename", { targetRevision: target, slug: "gone", name: "Gone" }), /no longer exists/);
  assert.deepEqual(await lastCall(), ["list", "--with-archived"], "an unlisted workspace is not renamed");

  // The plugin's own rules refuse before any write.
  const before = (await calls()).length;
  await assert.rejects(rpc("workspaces.sources", { targetRevision: target, slug: "team", sources: ["http://github.com/o/r"] }), /source must be https/);
  assert.equal((await calls()).length, before, "no CLI call for an invalid source");
  const many = (from) => Array.from({ length: 16 }, (_, i) => `https://github.com/o/r${from + i}`);
  await patch({ workspaces: [record("team", TEAM), record("a", OPS, many(0)), record("b", OPS, many(16)), record("c", OPS, many(32)), record("d", OPS, many(48))] });
  await assert.rejects(rpc("workspaces.sources", { targetRevision: target, slug: "team", sources: ["https://github.com/o/new"] }), /at most 64 different source repositories/);
  assert.deepEqual(await lastCall(), ["list", "--with-archived"], "the source cap is checked against a fresh list, before any update");
  // Reusing sources other workspaces already name stays within the cap.
  await rpc("workspaces.sources", { targetRevision: target, slug: "team", sources: ["https://github.com/o/r0"] });
  assert.deepEqual(await lastCall(), ["update", "--slug=team", "--source=https://github.com/o/r0"]);

  // A CLI refusal comes back in fixed words.
  await patch({ refuse: "workspace changed concurrently; reread and retry" });
  await assert.rejects(rpc("workspaces.delete", { targetRevision: target, slug: "team" }), (error) => {
    assert.match(error.message, /changed while Ghost Kitchen saved it/);
    assert.doesNotMatch(error.message, /SECRET_RELAY_TEXT/);
    return true;
  });
  await patch({ refuse: null });

  // First workspace: the cap and collisions refuse before the create; a named create passes sources.
  await rpc("start", { targetRevision: target, operation: "setup", credentials: {}, update: false, replaceSigningKey: false });
  await until(() => rpc("status"), ({ job }) => job?.phase === "done", "setup");
  const run = async (request) => {
    await rpc("start", { targetRevision: target, operation: "workspace", ...request });
    return until(() => rpc("status"), ({ job }) => job?.phase !== "running", "the workspace job");
  };
  await patch({ workspaces: Array.from({ length: 32 }, (_, i) => record(`w${i}`, OPS)) });
  const capped = await run({ channel: TEAM, name: "Payments Review" });
  assert.equal(capped.job.phase, "error");
  assert.match(capped.job.message, /32 workspaces, the most your hosted daemon uses/);
  assert.ok(!(await calls()).some(([verb]) => verb === "create"));
  await patch({ workspaces: [record("ops", OPS)] });
  assert.match((await run({ channel: TEAM, name: "Ops" })).job.message, /already have a workspace named ops for another channel/);
  const created = await run({ channel: TEAM, name: "Payments Review", sources: ["https://github.com/o/a"] });
  assert.equal(created.job.phase, "done", created.job.message);
  assert.match(created.job.message, /payments-review is ready.*within about a minute/);
  const create = (await calls()).find(([verb]) => verb === "create");
  assert.deepEqual(create, ["create", "--slug=payments-review", "--name=Payments Review", `--channel=${TEAM}`, "--gateway=" + "d".repeat(64), "--source=https://github.com/o/a"]);
  assert.equal(created.readyWorkspace.slug, "payments-review");

  // A read shares the list with First workspace, and deleting the prepared workspace clears its ready row.
  await rpc("workspaces.delete", { targetRevision: target, slug: "payments-review" });
  assert.deepEqual(await lastCall(), ["delete", "--slug=payments-review"]);
  const afterDelete = await rpc("status");
  assert.equal(afterDelete.readyWorkspace, null, "a confirmed delete clears the ready row at once");
  assert.ok(!afterDelete.workspaces.some(({ slug }) => slug === "payments-review"));
  await patch({ workspaces: [record("ops", OPS), record("other", TEAM)] });
  await rpc("workspaces.read", { targetRevision: target });
  assert.deepEqual((await rpc("status")).workspaces, [{ slug: "ops", channel: OPS, directory: "ops" }, { slug: "other", channel: TEAM, directory: "other" }]);
  await patch({ workspaces: [record("ops", OPS)] });

  // Hidden workspaces are reported; a failed read is unknown, never empty.
  await patch({ capped: true });
  assert.equal((await rpc("workspaces.read", { targetRevision: target })).capped, true);
  // A workspace on an archived channel is listed apart, with its channel's name.
  const retired = { ...record("old", TEAM), channel_name: "old-team" };
  await patch({ archived: [retired] });
  const withArchived = await rpc("workspaces.read", { targetRevision: target });
  assert.deepEqual(withArchived.onArchivedChannels.map(({ slug, channel_name }) => [slug, channel_name]), [["old", "old-team"]]);
  assert.ok(!withArchived.workspaces.some(({ slug }) => slug === "old"));
  await patch({ archived: [] });
  await patch({ failList: true });
  await assert.rejects(rpc("workspaces.read", { targetRevision: target }), (error) => {
    assert.match(error.message, /unknown, not absent/);
    assert.doesNotMatch(error.message, /SECRET_RELAY_TEXT/);
    return true;
  });
  await patch({ failList: false, holdList: 1500 });
  // A write arriving during a short read refuses at once; a read waits.
  const slow = rpc("workspaces.read", { targetRevision: target });
  await delay(300);
  await assert.rejects(rpc("workspaces.delete", { targetRevision: target, slug: "ops" }), /already running/);
  assert.equal((await rpc("workspaces.read", { targetRevision: target })).workspaces.length, 1);
  await slow;
});
