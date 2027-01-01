import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

// Install Paseo and the matching @getpaseo/client under PASEO_TEST_PREFIX.
// The editor is bundled with its real React, Zod and plugin SDK. Paseo's host
// UI components are replaced by named placeholders, so the hook-free view
// returns an element tree that this test inspects and presses.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");

const hostComponents = [
  "SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow",
  "SettingsSection", "SettingsSelect", "SettingsSwitch", "TextInput",
];
const stubs = {
  "react-native": `export const View = "View";`,
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};

const root = await mkdtemp(join(tmpdir(), "buzz-agent-settings-test-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "editor.mjs");
await build({
  entryPoints: [fileURLToPath(new URL("./client/agent-settings.tsx", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "esm", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
  plugins: [{ name: "host-ui", setup(builder) {
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(\/ui)?)$/ }, ({ path }) => ({ path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
  } }],
});
const shared = join(root, "shared.mjs");
await build({
  entryPoints: [fileURLToPath(new URL("./shared/agent-settings.ts", import.meta.url))],
  outfile: shared, bundle: true, platform: "node", format: "esm",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
});
const editor = await import(pathToFileURL(output).href);
const contract = await import(pathToFileURL(shared).href);

const A = "a".repeat(64);
const B = "b".repeat(64);
const agents = [{ pubkey: A, name: "Ada" }, { pubkey: B, name: "Bea" }];
const settings = (patch = {}) => ({
  runtime: "claude", model: "claude-opus-5-5", effort: "high", fast: true,
  instructions: "Review carefully.", environment: { TZ: "UTC" }, ...patch,
});
const summary = (pubkey, patch = {}) => ({
  pubkey, name: pubkey === A ? "Ada" : "Bea", revision: 1,
  desired: settings(), applied: settings(), known: true, pending: false, ...patch,
});
const flush = () => new Promise((resolve) => setImmediate(resolve));

function harness() {
  const calls = [];
  const call = (method) => (input) => {
    let resolve, reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    calls.push({ method, input, resolve, reject });
    return promise;
  };
  const controller = editor.createAgentSettingsController({
    read: call("read"), save: call("save"), apply: call("apply"),
  });
  const props = { targetRevision: "target-1", agents, blocked: false, job: null };
  const configure = (patch = {}) => { Object.assign(props, patch); controller.configure({ ...props }); };
  configure();
  const last = (method) => calls.findLast((entry) => entry.method === method);
  const state = () => controller.getSnapshot();
  const answer = async (method, value) => { last(method).resolve(value); await flush(); };
  const fail = async (method) => { last(method).reject(new Error("refused")); await flush(); };
  const count = (method) => calls.filter((entry) => entry.method === method).length;
  const load = async (agent, value = summary(agent)) => {
    controller.select(agent);
    assert.deepEqual(last("read").input, { targetRevision: props.targetRevision, agent });
    await answer("read", value);
  };
  const edit = (patch) => controller.edit(patch, state().formKey);
  const apply = () => controller.apply(state().summary.revision, state().formKey);
  const save = () => controller.save(state().formKey);
  return { controller, calls, configure, last, state, answer, fail, count, load, edit, apply, save };
}

// Expand hook-free function components and fragments into plain nodes.
function render(snapshot, controller) {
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
  walk(expand(editor.AgentSettingsView({ snapshot, controller })));
  return {
    nodes,
    text: nodes.map(({ props }) => [props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => nodes.find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    field: (label) => nodes.find(({ props }) => props.label === label || props.accessibilityLabel === label),
  };
}
const view = (h) => render(h.state(), h.controller);

test("validation follows the agreed bounds and protected names, with specific errors", () => {
  const valid = settings({ runtime: "buzz-agent", model: "qwen/qwen3-coder", effort: "max" });
  assert.equal(contract.agentSettingsValue.safeParse(valid).success, true);
  const issues = (value) => contract.agentSettingsValue.safeParse(value).error?.issues.map(({ message }) => message) ?? [];
  assert.deepEqual(issues(settings({ runtime: "buzz-agent", model: null })), ["Ghost Kitchen agent requires a model."]);
  assert.deepEqual(issues(settings({ runtime: "codex", model: null, effort: "xhigh", fast: true })), []);
  assert.equal(issues(settings({ model: " padded" })).length, 1);
  assert.equal(issues(settings({ model: "é".repeat(128) })).length, 0);
  assert.equal(issues(settings({ model: "é".repeat(128) + "x" })).length, 1);
  assert.equal(issues(settings({ model: "a\u0085b" })).length, 1);
  assert.equal(issues(settings({ instructions: "€".repeat(5461) + "a" })).length, 0);
  assert.equal(issues(settings({ instructions: "€".repeat(5462) })).length, 1);
  assert.equal(issues(settings({ instructions: "a\0b" })).length, 1);
  assert.equal(issues(settings({ instructions: "lone \ud800" })).length, 1);
  assert.equal(issues(settings({ instructions: "pair 😀\n\ttabs" })).length, 0);
  assert.equal(contract.agentSettingsValue.safeParse(settings({ effort: "turbo" })).success, false);
  assert.equal(contract.agentSettingsValue.safeParse(settings({ runtime: "goose" })).success, false);
  // Gemini and Grok run on ACP CLIs; their models are optional, like Codex and Claude Code.
  assert.deepEqual(issues(settings({ runtime: "gemini", model: null })), []);
  assert.deepEqual(issues(settings({ runtime: "grok", model: null })), []);

  const refused = [
    "BUZZ_ACP_NO_PRESENCE", "buzz_relay_url", "NOSTR_PRIVATE_KEY", "GITHUB_TOKEN", "gh_token",
    "DB_PASSWORD", "MY_SECRET", "SSH_PRIVATE_KEY", "OTHER_AUTH_TAG", "OPENAI_API_KEY", "api_key",
    "PATH", "home", "CODEX_HOME", "ENV", "BASH_ENV", "NODE_OPTIONS", "PYTHONPATH", "LD_PRELOAD",
    "dyld_insert_libraries", "ANTHROPIC_MODEL", "anthropic_model", "1TZ", "A-B", "", "A".repeat(129),
  ];
  for (const name of refused) assert.ok(contract.environmentNameError(name), name);
  for (const name of ["TZ", "LANG", "LC_ALL", "TOKENIZERS_PARALLELISM", "KEYBOARD", "AUTHOR", "PATHS", "_X", "A".repeat(128)])
    assert.equal(contract.environmentNameError(name), null, name);
  assert.match(contract.environmentNameError("GITHUB_TOKEN"), /credential/);
  assert.match(contract.environmentNameError("BUZZ_X"), /reserved for Ghost Kitchen/);
  assert.match(contract.environmentNameError("LD_PRELOAD"), /processes start/);
  assert.match(contract.environmentNameError("ANTHROPIC_MODEL"), /Model field/);
  assert.equal(contract.environmentValueError("ü".repeat(128)), null);
  assert.ok(contract.environmentValueError("ü".repeat(128) + "x"));
  assert.ok(contract.environmentValueError("UTC\r"));
  // Credential-shaped values are refused whatever the name.
  for (const value of [
    "postgres://app:hunter2@db.internal/main", "redis://:hunter2@cache:6379",
    "ghp_" + "a".repeat(36), "github_pat_" + "a".repeat(30), "sk-ant-" + "a".repeat(30),
    "AKIA" + "A".repeat(16), "-----BEGIN OPENSSH PRIVATE KEY-----", "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.sig",
  ]) assert.match(contract.environmentValueError(value) ?? "", /looks like a credential/, value);
  for (const value of ["sk-SK", "en_US.UTF-8", "https://example.com/docs", "Europe/Paris", "0"])
    assert.equal(contract.environmentValueError(value), null, value);
  const sixteen = Object.fromEntries(Array.from({ length: 16 }, (_, i) => [`V${i}`, "x"]));
  assert.equal(issues(settings({ environment: sixteen })).length, 0);
  assert.deepEqual(issues(settings({ environment: { ...sixteen, V16: "x" } })), ["Use at most 16 environment variables."]);

  // Invalid lines are reported one by one; every allowed entry is kept.
  const parsed = contract.parseEnvironment("TZ=UTC\nGITHUB_TOKEN=ghp_x\n\nno separator\nLANG=en_US.UTF-8\nTZ=Europe/Paris\nURL=a=b");
  assert.deepEqual(parsed.environment, { TZ: "UTC", GITHUB_TOKEN: "ghp_x", LANG: "en_US.UTF-8", URL: "a=b" });
  assert.equal(parsed.errors.length, 3);
  assert.match(parsed.errors.join("\n"), /Line 4: Use NAME=value/);
  assert.match(parsed.errors.join("\n"), /Line 6: This variable is already set above/);
  assert.match(parsed.errors.join("\n"), /Line 2: This name marks a credential/);
  // Diagnostics never repeat entered text, and work stays bounded.
  const pasted = contract.parseEnvironment("ghp_" + "b".repeat(36) + "\n$(curl x)=1\nDSN=mysql://u:p4ss@h/d");
  assert.doesNotMatch(pasted.errors.join("\n"), /ghp_|curl|p4ss/);
  assert.equal(pasted.errors.length, 3);
  const flood = contract.parseEnvironment("x\n".repeat(200_000));
  assert.equal(flood.errors.length, contract.agentSettingsLimits.errors);
  assert.match(flood.errors[0], /at most 16 environment variables/);
  assert.match(flood.errors.at(-1), /more problems/);
  assert.deepEqual(
    contract.environmentCredentialLines([
      "TZ=UTC", "GH_TOKEN=abc", "GH_TOKEN=", "ghp_" + "c".repeat(36),
      "-----BEGIN RSA PRIVATE KEY-----", "MIIEowIBAAKCAQEA", "DATABASE_URL=host=db password=hunter2",
      "DATABASE_URL=postgres://db/main?sslmode=require&password=hunter2", "DATABASE_URL=postgres://db/main", "LANG=C",
    ].join("\r\n")),
    [2, 4, 5, 7, 8],
  );
  // Command selectors are refused alongside runtime and credential names.
  for (const name of ["EDITOR", "visual", "PAGER", "GIT_PAGER", "MANPAGER", "GIT_SSH_COMMAND", "PROMPT_COMMAND", "BUILD_CMD", "GIT_EDITOR", "SSH_ASKPASS", "SHELL", "GIT_SSH", "BROWSER"])
    assert.match(contract.environmentNameError(name) ?? "", /selects a command/, name);
  for (const value of ["host=db password=hunter2", "postgres://db/x?password=hunter2", "password=hunter2 host=db", "postgres://db/x?pass%77ord=hunter2", "postgres://db/x?%70assword=hunter2", "postgres://db/x?pass%77ord=%26hunter2", "postgres://db/x?sslmode=require;PWD=hunter2"])
    assert.match(contract.environmentValueError(value) ?? "", /looks like a credential/, value);
  for (const value of ["postgres://us%3Aer@db/x", "postgres://db/x?password=", "postgres://db/x?passwords=1&sslmode=require", "https://example.com/?q=a%26password%3Db"])
    assert.equal(contract.environmentValueError(value), null, value);
  assert.deepEqual(contract.environmentCredentialLines("DATABASE_URL=password=hunter2 host=db\nDSN=postgres://db/x?pass%77ord=hunter2\nTZ=UTC"), [1, 2]);
  const proto = contract.parseEnvironment("__proto__=x");
  assert.deepEqual(Object.keys(proto.environment), ["__proto__"]);
  assert.equal(Object.getPrototypeOf(proto.environment), Object.prototype);
  assert.equal(contract.formatEnvironment({ TZ: "UTC", LANG: "C" }), "TZ=UTC\nLANG=C");

  // Contract shapes: apply carries the reviewed revision.
  assert.equal(contract.agentSettingsRead.name, "setup.agent-settings.read");
  assert.equal(contract.agentSettingsSave.name, "setup.agent-settings.save");
  assert.equal(contract.agentSettingsApply.name, "setup.agent-settings.apply");
  assert.equal(contract.agentSettingsApply.input.safeParse({ targetRevision: "t", agent: A }).success, false);
  assert.equal(contract.agentSettingsApply.input.safeParse({ targetRevision: "t", agent: A, revision: 2 }).success, true);
  assert.equal(contract.agentSettingsSummary.safeParse(summary(A, { pubkey: "A".repeat(64) })).success, false);
  assert.equal(contract.agentSettingsSummary.safeParse(summary(A, { revision: -1 })).success, false);
});

test("switching agents never leaks unsaved values, and stale reads are fenced", async () => {
  const h = harness();
  assert.equal(h.count("read"), 0, "nothing loads before a selection");
  await h.load(A);
  assert.equal(h.state().form.instructions, "Review carefully.");
  h.edit({ instructions: "UNSAVED FOR ADA", environment: "TZ=Asia/Tokyo" });
  assert.equal(editor.isDirty(h.state()), true);
  const formKey = h.state().formKey;
  await h.load(B, summary(B, { desired: settings({ instructions: "Bea's own", environment: {} }) }));
  assert.equal(h.state().form.instructions, "Bea's own");
  assert.equal(h.state().form.environment, "");
  assert.notEqual(h.state().formKey, formKey, "uncontrolled inputs remount");
  assert.doesNotMatch(JSON.stringify(h.state()), /UNSAVED FOR ADA|Asia\/Tokyo/);
  await h.load(A);
  assert.equal(h.state().form.instructions, "Review carefully.");
  assert.equal(h.count("save") + h.count("apply"), 0, "selection never saves or applies");

  // A slow read for Ada lands after Bea is selected.
  h.controller.select(B);
  const slow = h.last("read");
  h.controller.select(A);
  await h.answer("read", summary(A, { desired: settings({ instructions: "Ada fresh" }) }));
  slow.resolve(summary(B, { desired: settings({ instructions: "Bea stale" }) }));
  await flush();
  assert.equal(h.state().agent, A);
  assert.equal(h.state().form.instructions, "Ada fresh");

  // A summary for another agent is refused.
  h.controller.select(B);
  await h.answer("read", summary(A));
  assert.equal(h.state().failed, true);
  assert.equal(h.state().form, null);
});

test("save is local only; apply sends the reviewed revision and never claims success", async () => {
  const h = harness();
  await h.load(A, summary(A, { revision: 4 }));
  assert.equal(editor.canSave(h.state()), false, "nothing to save");
  h.edit({ model: "  claude-sonnet-5-5 ", effort: "max", environment: "TZ=UTC\nLANG=C.UTF-8" });
  assert.equal(editor.canApply(h.state()), false, "unsaved edits block apply");
  assert.match(view(h).action("Apply saved settings").props.label, /Save or discard/);
  view(h).action("Save settings").props.onPress();
  assert.deepEqual(h.last("save").input, {
    targetRevision: "target-1", agent: A, revision: 4, replaceUnknown: false,
    settings: settings({ model: "claude-sonnet-5-5", effort: "max", environment: { TZ: "UTC", LANG: "C.UTF-8" } }),
  });
  assert.equal(editor.isEditable(h.state()), false, "editing pauses while saving");
  const saved = summary(A, { revision: 5, desired: h.last("save").input.settings });
  await h.answer("save", saved);
  assert.equal(h.count("apply"), 0, "save does not apply");
  assert.match(view(h).text, /Saved on this host\. Ada keeps its current settings until you apply/);
  assert.match(view(h).text, /Saved on this host and not yet applied/);
  assert.equal(editor.isDirty(h.state()), false);

  view(h).action("Apply saved settings").props.onPress();
  assert.deepEqual(h.last("apply").input, { targetRevision: "target-1", agent: A, revision: 5 });
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  assert.equal(editor.isEditable(h.state()), false);
  assert.doesNotMatch(view(h).text, /match the last apply/);
  assert.match(view(h).text, /Applying the saved settings for Ada/);

  // The parent's job runs, then finishes; only then is the summary refreshed.
  h.configure({ blocked: true, job: { phase: "running", message: "Applying", serial: 1 } });
  assert.equal(h.count("read"), 1);
  h.configure({ blocked: false, job: { phase: "done", message: "Agent settings applied.", serial: 2 } });
  assert.equal(h.count("read"), 2);
  await h.answer("read", summary(A, { revision: 5, desired: saved.desired, applied: saved.desired }));
  assert.equal(h.state().awaitingJob, false);
  assert.match(view(h).text, /Saved settings match the last apply confirmed/);
});

test("an apply whose job ends before the RPC returns still converges", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const h = harness();
  const next = settings({ model: "next" });
  await h.load(A, summary(A, { revision: 3, desired: next }));
  h.apply();
  h.configure({ blocked: true, job: { phase: "running", message: "Applying", serial: 3 } });
  h.configure({ blocked: false, job: { phase: "done", message: "Agent settings applied.", serial: 4 } });
  assert.equal(h.count("read"), 1, "reads wait for the apply response");
  await h.answer("apply", { accepted: true });
  assert.equal(h.count("read"), 2);
  await h.answer("read", summary(A, { revision: 3, desired: next, applied: next }));
  assert.equal(h.state().awaitingJob, false);
  assert.equal(editor.isEditable(h.state()), true);
  t.mock.timers.tick(60_000);
  assert.equal(h.count("read"), 2, "no confirmation timer is left behind");
});

test("applies confirm without relying on distinct job messages", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const h = harness();
  const job = { phase: "done", message: "Agent settings applied.", serial: 5 };
  h.configure({ job });
  const one = settings({ model: "one", environment: { TZ: "UTC", LANG: "C" } });
  await h.load(A, summary(A, { revision: 1, desired: one, applied: settings() }));
  h.apply();
  await h.answer("apply", { accepted: true });
  h.configure({ job: { ...job } });
  assert.equal(h.count("read"), 1);
  t.mock.timers.tick(1000);
  assert.equal(h.count("read"), 2);
  // Equal settings in another environment order are the same settings.
  await h.answer("read", summary(A, { revision: 1, desired: one, applied: { ...one, environment: { LANG: "C", TZ: "UTC" } } }));
  assert.equal(h.state().awaitingJob, false);
  assert.match(view(h).text, /Saved settings match the last apply confirmed/);

  const two = settings({ model: "two" });
  h.edit({ model: "two", environment: "" });
  h.save();
  await h.answer("save", summary(A, { revision: 2, desired: two, applied: one }));
  h.apply();
  assert.equal(h.last("apply").input.revision, 2);
  await h.answer("apply", { accepted: true });
  h.configure({ job: { ...job } });
  t.mock.timers.tick(1000);
  await h.answer("read", summary(A, { revision: 2, desired: two, applied: one, pending: true }));
  assert.equal(h.state().awaitingJob, true, "a pending record keeps waiting");
  assert.equal(editor.isEditable(h.state()), false);
  t.mock.timers.tick(2000);
  await h.answer("read", summary(A, { revision: 2, desired: two, applied: two }));
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 4);
});

test("confirmation is bounded and stays locked until a reload succeeds", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const h = harness();
  const next = settings({ model: "next" });
  const before = summary(A, { revision: 2, desired: next });
  const inFlight = { ...before, pending: true };
  await h.load(A, before);
  h.apply();
  await h.answer("apply", { accepted: true });
  for (const delay of editor.applyConfirmationDelays) {
    t.mock.timers.tick(delay);
    if (delay === 4000) await h.fail("read");
    else await h.answer("read", inFlight);
  }
  const reads = 1 + editor.applyConfirmationDelays.length;
  assert.equal(h.count("read"), reads);
  assert.equal(h.state().awaitingJob, true, "writes stay locked without an outcome");
  assert.equal(h.state().failed, false, "a refused confirmation read keeps the form");
  assert.match(h.state().notice.message, /not confirmed yet/);
  assert.equal(editor.canApply(h.state()), false);
  assert.equal(view(h).action("Reload settings").props.disabled, false);
  t.mock.timers.tick(60_000);
  assert.equal(h.count("read"), reads, "the backoff is bounded");
  view(h).action("Reload settings").props.onPress();
  await h.answer("read", inFlight);
  assert.equal(h.state().awaitingJob, false);
  assert.equal(view(h).action("Retry apply").props.disabled, false, "a stuck apply can be retried");

  // The record, not the failed job, reports the outcome.
  view(h).action("Retry apply").props.onPress();
  await h.answer("apply", { accepted: true });
  h.configure({ blocked: true, job: { phase: "running", message: "Applying", serial: 6 } });
  t.mock.timers.tick(60_000);
  assert.equal(h.count("read"), reads + 1, "no reads while the job runs");
  h.configure({ blocked: false, job: { phase: "error", message: "Deploy refused.", serial: 7 } });
  await h.answer("read", before);
  assert.equal(h.state().awaitingJob, false);
  assert.match(h.state().notice.message, /did not complete/);
  assert.equal(editor.canApply(h.state()), true);
});

test("the agent's record, not the global job, decides the outcome", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const h = harness();
  const next = settings({ model: "next" });
  const pending = summary(A, { revision: 4, pending: true, desired: next, applied: next });
  const done = summary(A, { revision: 4, desired: next, applied: next });
  await h.load(A, pending);
  view(h).action("Retry apply").props.onPress();
  await h.answer("apply", { accepted: true });
  t.mock.timers.tick(1000);
  // A read that returns while an unrelated job runs.
  h.configure({ blocked: true, job: { phase: "running", message: "Preparing workspace", serial: 8 } });
  await h.answer("read", pending);
  assert.equal(h.state().awaitingJob, true);
  h.configure({ blocked: false, job: { phase: "done", message: "Workspace ready", serial: 9 } });
  await h.answer("read", pending);
  assert.equal(h.state().awaitingJob, true, "an unrelated job ending is not this apply's outcome");
  assert.equal(editor.canApply(h.state()), false);
  t.mock.timers.tick(1000);
  await h.answer("read", done);
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.state().notice, null);

  // Settings that already match the last confirmed apply need no action.
  const current = view(h);
  assert.match(current.text, /Saved settings match the last apply confirmed/);
  assert.equal(current.action("Apply saved settings").props.disabled, true);
  assert.match(current.action("Apply saved settings").props.label, /already applied/);
});

test("a lost apply response is confirmed from the record before writes resume", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const h = harness();
  const next = settings({ model: "next" });
  const before = summary(A, { revision: 6, desired: next });
  const done = { ...before, applied: next };
  await h.load(A, before);

  // Accepted, then the response was lost: the record is pending.
  h.apply();
  await h.fail("apply");
  await h.answer("read", { ...before, pending: true });
  assert.equal(h.state().awaitingJob, true);
  assert.equal(editor.canApply(h.state()), false);
  assert.equal(editor.isEditable(h.state()), false);
  assert.match(h.state().notice.message, /Cannot confirm whether the apply for Ada finished/);
  t.mock.timers.tick(1000);
  await h.answer("read", done);
  assert.equal(h.state().awaitingJob, false);
  assert.match(view(h).text, /Saved settings match the last apply confirmed/);

  // Refused or never delivered: nothing is pending, so writes resume.
  await h.load(B, summary(B, { revision: 6, desired: next }));
  h.apply();
  await h.fail("apply");
  await h.answer("read", summary(B, { revision: 6, desired: next }));
  assert.equal(h.state().awaitingJob, false);
  assert.match(h.state().notice.message, /did not complete/);
  assert.equal(editor.canApply(h.state()), true);

  // The recovery read also fails: nothing is known, so writes stay locked.
  h.apply();
  await h.fail("apply");
  await h.fail("read");
  assert.equal(h.state().awaitingJob, true);
  assert.equal(editor.canApply(h.state()), false);
  assert.equal(editor.canSave(h.state()), false);
  t.mock.timers.tick(1000);
  await h.answer("read", summary(B, { revision: 6, desired: next, applied: next }));
  assert.equal(h.state().awaitingJob, false);
});

test("disposal refuses actions and resumes an unfinished confirmation", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const h = harness();
  const next = settings({ model: "next" });
  await h.load(A, summary(A, { revision: 2, desired: next }));
  const press = view(h).action("Apply saved settings").props.onPress;
  h.apply();
  await h.answer("apply", { accepted: true });
  h.controller.dispose();
  t.mock.timers.tick(60_000);
  assert.equal(h.count("read"), 1, "no reads after cleanup");
  h.controller.refresh(h.state().formKey);
  h.controller.select(B);
  press();
  assert.equal(h.count("read") + h.count("apply"), 2, "captured actions are refused after cleanup");
  h.configure();
  assert.equal(h.count("read"), 2, "setup resumes the confirmation");
  await h.answer("read", summary(A, { revision: 2, desired: next, applied: next }));
  assert.equal(h.state().awaitingJob, false);

  // Disposed before the apply response, then during its recovery read.
  for (const lose of [false, true]) {
    const g = harness();
    await g.load(A, summary(A, { revision: 2, desired: next }));
    g.apply();
    if (lose) await g.fail("apply");
    g.controller.dispose();
    await g.answer(lose ? "read" : "apply", lose ? summary(A, { revision: 2, desired: next }) : { accepted: true });
    assert.equal(g.state().busy, null);
    assert.equal(g.state().awaitingJob, true, "an apply in flight stays unresolved");
    g.configure();
    await g.answer("read", summary(A, { revision: 2, desired: next, pending: true }));
    assert.equal(g.state().awaitingJob, true);
    assert.equal(editor.canSave(g.state()), false);
    t.mock.timers.tick(1000);
    await g.answer("read", summary(A, { revision: 2, desired: next, applied: next }));
    assert.equal(g.state().awaitingJob, false);
  }
});

test("the first render already has the parent's agents", () => {
  const controller = editor.startAgentSettings(
    { read: async () => { throw new Error("unused"); }, save: async () => { throw new Error("unused"); }, apply: async () => { throw new Error("unused"); } },
    { targetRevision: "target-1", agents, blocked: false, job: null },
  );
  const first = render(controller.getSnapshot(), controller);
  assert.ok(first.field("Agent to configure"));
  assert.doesNotMatch(first.text, /No remote agent on this host can be edited/);
});

test("stale applies and conflicting saves reload for review", async () => {
  const h = harness();
  await h.load(A, summary(A, { revision: 2, desired: settings({ model: "claude-x" }) }));
  h.apply();
  assert.equal(h.last("apply").input.revision, 2);
  await h.fail("apply");
  assert.equal(h.count("read"), 2, "a refused apply reloads");
  await h.answer("read", summary(A, { revision: 3, desired: settings({ model: "claude-from-phone" }) }));
  assert.match(h.state().notice.message, /changed since you reviewed them\. Review/);
  assert.doesNotMatch(h.state().notice.message, /nothing was applied/, "a lost response proves nothing");
  assert.equal(h.state().notice.error, true);
  assert.equal(h.state().form.model, "claude-from-phone");
  assert.match(view(h).text, /The saved settings for Ada changed since you reviewed/);

  h.edit({ instructions: "mine" });
  h.save();
  await h.fail("save");
  await h.answer("read", summary(A, { revision: 4, desired: settings({ instructions: "theirs" }) }));
  assert.match(h.state().notice.message, /changed and do not contain your edits/);
  assert.equal(h.state().form.instructions, "theirs");

  h.edit({ instructions: "keep me" });
  h.save();
  await h.fail("save");
  await h.answer("read", summary(A, { revision: 4, desired: settings({ instructions: "theirs" }) }));
  assert.match(h.state().notice.message, /Your edits are kept/);
  assert.equal(h.state().form.instructions, "keep me");

  // The save committed but its response was lost.
  h.save();
  const attempted = h.last("save").input.settings;
  await h.fail("save");
  await h.answer("read", summary(A, { revision: 5, desired: attempted }));
  assert.equal(h.state().notice.error, false);
  assert.match(h.state().notice.message, /saved on this host\. The status above shows whether they are applied/);
  assert.equal(h.state().form.instructions, "keep me");
});

test("callbacks are bound to the form and revision they rendered", async () => {
  const h = harness();
  await h.load(A, summary(A, { revision: 7, pending: true }));
  const retry = view(h).action("Retry apply").props.onPress;
  h.controller.refresh(h.state().formKey);
  await h.answer("read", summary(A, { revision: 8, pending: true }));
  retry();
  assert.equal(h.count("apply"), 0, "a press rendered for revision 7 does not apply revision 8");
  view(h).action("Retry apply").props.onPress();
  assert.equal(h.last("apply").input.revision, 8);
  await h.answer("apply", { accepted: true });

  const g = harness();
  await g.load(A);
  const typeIntoAda = view(g).field("Model").props.onChangeText;
  const reloadAda = view(g).action("Reload settings").props.onPress;
  await g.load(B);
  typeIntoAda("late keystroke");
  const reads = g.count("read");
  reloadAda();
  assert.equal(g.count("read"), reads, "Ada's Reload press does not reload Bea");
  assert.equal(g.state().form.model, "claude-opus-5-5");
  assert.equal(editor.isDirty(g.state()), false);

  // Two agents at the same revision: Ada's controls never act on Bea.
  const k = harness();
  await k.load(A, summary(A, { revision: 7, desired: settings({ model: "ada-next" }) }));
  const adaApply = view(k).action("Apply saved settings").props.onPress;
  k.edit({ instructions: "Ada draft" });
  const adaSave = view(k).action("Save settings").props.onPress;
  const adaDiscard = view(k).action("Discard changes").props.onPress;
  await k.load(B, summary(B, { revision: 7, desired: settings({ model: "bea-next" }) }));
  adaApply();
  k.edit({ instructions: "Bea draft" });
  adaSave();
  adaDiscard();
  assert.equal(k.count("apply") + k.count("save"), 0);
  assert.equal(k.state().form.instructions, "Bea draft");
  await k.load(A, summary(A, { desired: null, applied: null, known: false }));
  const consent = view(k).field("Replace Ada's unknown launch settings with these values").props.onValueChange;
  await k.load(B, summary(B, { desired: null, applied: null, known: false }));
  consent(true);
  assert.equal(k.state().replaceUnknown, false);
});

test("each target gets its own controller", () => {
  const props = { targetRevision: "target-1", agents, disabled: false, job: null };
  const first = editor.AgentSettingsEditor(props);
  const second = editor.AgentSettingsEditor({ ...props, targetRevision: "target-2" });
  assert.equal(first.key, "target-1");
  assert.equal(second.key, "target-2");
  assert.equal(first.type, second.type);
  assert.notEqual(first.type, editor.AgentSettingsEditor);
});

test("another section's job that ends with the same words as the last still refreshes the summary", async () => {
  const done = (serial) => ({ phase: "done", message: "Workspace ready", serial });
  const h = harness();
  h.configure({ job: done(1) });
  await h.load(A);
  h.configure({ job: done(1) });
  assert.equal(h.count("read"), 1, "the same job state is not a new end");
  // The next job ran and ended between two polls with the same words.
  h.configure({ job: done(3) });
  assert.equal(h.count("read"), 2, "its end still re-reads the summary");
});

test("a failed refresh keeps the draft and blocks writes until a reload succeeds", async () => {
  const h = harness();
  await h.load(A);
  h.edit({ instructions: "draft in progress" });
  h.configure({ job: { phase: "done", message: "Workspace ready", serial: 10 } });
  await h.fail("read");
  assert.equal(h.state().failed, true);
  assert.equal(h.state().form.instructions, "draft in progress");
  assert.equal(editor.canSave(h.state()), false);
  assert.equal(editor.canApply(h.state()), false);
  assert.match(view(h).text, /Unsaved edits are kept; reload before saving/);
  view(h).action("Reload settings").props.onPress();
  await h.answer("read", summary(A));
  assert.equal(h.state().failed, false);
  assert.equal(h.state().form.instructions, "draft in progress");
  assert.equal(editor.canSave(h.state()), true);
});

test("pending applies offer only Retry apply with the saved revision", async () => {
  const h = harness();
  await h.load(A, summary(A, { revision: 7, pending: true, desired: settings({ model: "next" }) }));
  const pending = view(h);
  assert.match(pending.text, /may not have finished/);
  assert.equal(pending.action("Retry apply").props.disabled, false);
  assert.equal(pending.action("Save settings").props.disabled, true);
  assert.equal(pending.field("Harness").props.disabled, true);
  assert.equal(pending.field("Instructions for Ada").props.editable, false);
  h.edit({ model: "sneaky" });
  assert.equal(h.state().form.model, "next");
  pending.action("Retry apply").props.onPress();
  assert.deepEqual(h.last("apply").input, { targetRevision: "target-1", agent: A, revision: 7 });
});

test("unknown and legacy agents start from marked defaults; replacement needs consent", async () => {
  const h = harness();
  await h.load(A, summary(A, { desired: null, applied: null, known: false }));
  let current = view(h);
  assert.match(current.text, /no launch record for Ada/);
  assert.match(current.text, /defaults, which are not Ada's current values/);
  assert.equal(h.state().form.runtime, "codex");
  assert.equal(editor.canSave(h.state()), false);
  assert.equal(current.action("Apply saved settings").props.disabled, true);
  current.field("Replace Ada's unknown launch settings with these values").props.onValueChange(true);
  assert.equal(editor.canSave(h.state()), true);
  h.save();
  assert.equal(h.last("save").input.replaceUnknown, true);
  assert.deepEqual(h.last("save").input.settings, contract.defaultAgentSettings);
  h.controller.select(B);
  assert.equal(h.state().agent, A, "selection waits for the save");
  await h.answer("save", summary(A, { revision: 2, desired: contract.defaultAgentSettings, applied: null, known: false }));
  assert.equal(h.state().replaceUnknown, false, "consent is per save");

  await h.load(B, summary(B, { desired: null, applied: null, known: true }));
  current = view(h);
  assert.match(current.text, /Current detailed settings for Bea are unavailable/);
  assert.equal(current.field("Replace Bea's unknown launch settings with these values"), undefined);
  assert.equal(editor.canSave(h.state()), true);
  h.save();
  assert.equal(h.last("save").input.replaceUnknown, false);
});

test("harness changes keep effort and fast; Ghost Kitchen agent requires a model", async () => {
  const h = harness();
  await h.load(A, summary(A, { desired: settings({ runtime: "codex", model: null, effort: "xhigh", fast: true }) }));
  h.edit({ runtime: "claude" });
  assert.equal(h.state().form.effort, "xhigh");
  assert.equal(h.state().form.fast, true);
  h.edit({ runtime: "buzz-agent" });
  assert.equal(view(h).field("Model").props.error, "Ghost Kitchen agent requires a model.");
  assert.equal(editor.canSave(h.state()), false);
  h.edit({ model: "qwen/qwen3-coder" });
  assert.equal(editor.canSave(h.state()), true);
  // Credential input is rejected whole: the previous draft stays, nothing
  // from the rejected text is stored, and no value is silently emptied.
  h.edit({ environment: "TZ=UTC\nDATABASE_URL=postgres://db/main" });
  assert.equal(editor.canSave(h.state()), true);
  const working = h.state().form.environment;
  for (const pasted of [
    "TZ=UTC\nDATABASE_URL=postgres://app:hunter2@db/main",
    "TZ=UTC\nDATABASE_URL=host=db password=hunter2",
    "TZ=UTC\nDATABASE_URL=postgres://db/main?password=hunter2",
    "TZ=UTC\nDATABASE_URL=password=hunter2 host=db",
    "TZ=UTC\nDATABASE_URL=postgres://db/main?pass%77ord=hunter2",
    "TZ=UTC\nDATABASE_URL=postgres://db/main?pass%77ord=%26hunter2",
    "TZ=UTC\nghp_hunter2" + "x".repeat(30),
    "TZ=UTC\n-----BEGIN OPENSSH PRIVATE KEY-----\nhunter2bodyline\n-----END OPENSSH PRIVATE KEY-----",
    "TZ=UTC\nOPENAI_API_KEY=hunter2",
  ]) {
    h.edit({ environment: pasted });
    assert.equal(h.state().form.environment, working, pasted);
    assert.doesNotMatch(JSON.stringify(h.state()), /hunter2/);
    assert.doesNotMatch(view(h).text, /hunter2/);
    assert.match(h.state().notice.message, /looked like a credential, so that change was not accepted/);
  }
  h.edit({ environment: "TZ=UTC\nOPENAI_API_KEY=" });
  assert.match(view(h).field("Nonsecret environment").props.error, /Line 2: This name marks a credential/);
  assert.equal(editor.canSave(h.state()), false);
  // One paste cannot make the editor store or validate unbounded text.
  h.edit({ instructions: "i".repeat(1_000_000), model: "m".repeat(100_000), environment: "A=1\n".repeat(100_000) });
  const limits = contract.agentSettingsLimits;
  assert.equal(h.state().form.instructions.length, limits.instructionsText);
  assert.equal(h.state().form.model.length, limits.modelText);
  assert.ok(h.state().form.environment.length <= limits.environmentText + 1);
  assert.match(view(h).field("Instructions").props.error, /longer than 16384 bytes/);
  assert.match(view(h).field("Model").props.error, /longer than 256 bytes/);
  view(h).action("Discard changes").props.onPress();
  assert.equal(h.state().form.runtime, "codex");
  assert.equal(editor.isDirty(h.state()), false);
});

test("global jobs and target changes block and fence editor requests", async () => {
  const h = harness();
  h.configure({ blocked: true, job: { phase: "running", message: "Setup", serial: 11 } });
  h.controller.select(A);
  assert.equal(h.state().agent, "", "selection waits for the job");
  h.configure({ blocked: false, job: { phase: "done", message: "Setup done", serial: 12 } });
  await h.load(A);
  h.edit({ instructions: "draft" });
  h.configure({ blocked: true, job: { phase: "running", message: "Workspace", serial: 13 } });
  assert.equal(editor.isEditable(h.state()), false);
  assert.equal(view(h).action("Save settings").props.disabled, true);
  assert.equal(view(h).field("Agent to configure").props.disabled, true);
  h.configure({ blocked: false, job: { phase: "done", message: "Workspace ready", serial: 14 } });
  await h.answer("read", summary(A));
  assert.equal(h.state().form.instructions, "draft", "an unchanged refresh keeps unsaved edits");

  // A target change during a save drops the selection and the late result.
  h.save();
  h.configure({ targetRevision: "target-2" });
  assert.equal(h.state().agent, "");
  assert.equal(h.state().form, null);
  await h.answer("save", summary(A, { revision: 2 }));
  assert.equal(h.state().summary, null);
  assert.equal(h.state().agent, "");

  // An agent removed from the list is deselected.
  await h.load(B);
  h.configure({ agents: [agents[0]] });
  assert.equal(h.state().agent, "");
  assert.equal(h.state().form, null);
});

test("unmount fences in-flight results and remount reloads", async () => {
  const h = harness();
  h.controller.select(A);
  h.controller.dispose();
  await h.answer("read", summary(A, { desired: settings({ instructions: "late" }) }));
  assert.equal(h.state().summary, null);
  h.configure();
  assert.equal(h.count("read"), 2);
  await h.answer("read", summary(A));
  assert.equal(h.state().form.instructions, "Review carefully.");
});

test("missing signer, empty lists and read failures show the recovery path", async () => {
  const h = harness();
  h.configure({ agents: [] });
  let current = view(h);
  assert.match(current.text, /original enrolled host/);
  assert.match(current.text, /restore that host's private journal and signer backup/);
  assert.equal(current.field("Agent to configure"), undefined);

  h.configure({ agents });
  h.controller.select(A);
  await h.fail("read");
  current = view(h);
  assert.match(current.text, /Cannot read settings for Ada/);
  assert.match(current.text, /Agents already hosted in your channels keep working/);
  assert.equal(current.action("Save settings"), undefined);
  current.action("Reload settings").props.onPress();
  await h.answer("read", summary(A));
  assert.equal(h.state().failed, false);
});

test("every view state has one labelled owner per action and input", async () => {
  const h = harness();
  const states = [];
  states.push(view(h));
  await h.load(A, summary(A, { desired: settings({ model: "x" }) }));
  h.edit({ model: "y" });
  states.push(view(h));
  await h.load(B, summary(B, { pending: true }));
  states.push(view(h));
  await h.load(A, summary(A, { desired: null, applied: null, known: false }));
  states.push(view(h));
  for (const { nodes } of states) {
    const actions = nodes.filter(({ type }) => type === "SettingsAction").map(({ props }) => props.actionLabel);
    assert.ok(actions.every(Boolean));
    assert.equal(new Set(actions).size, actions.length, actions.join(", "));
    for (const { type, props } of nodes) {
      if (type === "TextInput") assert.ok(props.accessibilityLabel);
      if (type.startsWith("Settings") && type !== "SettingsCard") assert.ok(props.label || props.title, type);
    }
  }
});

test("environment policy matches the shared Rust fixture", async () => {
  const { readFile } = await import("node:fs/promises");
  const cases = JSON.parse(await readFile(new URL("../../test-fixtures/paseo-agent-environment.json", import.meta.url), "utf8"));
  for (const item of cases) assert.equal(contract.environmentErrors({ [item.name]: item.value }).length === 0, item.allowed, "environment fixture rejected or accepted incorrectly");
});
