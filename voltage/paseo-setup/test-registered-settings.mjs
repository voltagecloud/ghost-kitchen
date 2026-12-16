import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

// Install Paseo and the matching @getpaseo/client under PASEO_TEST_PREFIX.
// The owner editor is bundled with its real React, Zod and plugin SDK. Host
// UI components become named placeholders; useRpc calls the fixture below.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");

const root = await mkdtemp(join(tmpdir(), "buzz-registered-settings-test-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "editor.cjs");
const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect", "SettingsSwitch", "TextInput"];
await build({
  entryPoints: [fileURLToPath(new URL("./client/registered-settings.tsx", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
  plugins: [{ name: "host", setup(builder) {
    builder.onResolve({ filter: /^react(?:\/jsx-runtime)?$/ }, (args) => ({ path: load.resolve(args.path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(?:\/ui)?)$/ }, (args) => ({ path: args.path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: path === "react-native" ? 'export const Pressable = "Pressable"; export const View = "View"; export const Text = "Text";'
      : path.endsWith("/ui")
      ? hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n") + "\nexport async function copyText() {}"
      // As Paseo's callPluginRpc does, parse each answer with the contract's output schema.
      : "export function useRpc(contract) { return async (input) => contract.output.parseAsync(await globalThis.__registeredFixture(contract.name, input)); }"
        + "\nexport async function openExternalUrl() {}" }));
  } }],
});
const { RegisteredSettingsEditor } = load(output);
const sharedOutput = join(root, "shared.cjs");
await build({
  entryPoints: [fileURLToPath(new URL("./shared/registered-settings.ts", import.meta.url))],
  outfile: sharedOutput, bundle: true, platform: "node", format: "cjs",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
});
const contract = load(sharedOutput);

const DESKTOP = "d1".repeat(32);
const settings = (patch = {}) => ({ runtime: "codex", model: null, effort: null, instructions: "Desktop-created fixture", ...patch });
const summary = (patch = {}) => ({ agent: DESKTOP, revision: "7", settings: settings(), recovery: null, ...patch });
const withheld = () => summary({ settings: settings({ instructions: null }), recovery: { code: "stored_instructions_unavailable", stored_bytes: 40000 } });
const flush = () => act(() => new Promise((resolve) => setImmediate(resolve)));

/** Every RPC waits for the test to answer it, in call order. */
function rpc() {
  const calls = [];
  globalThis.__registeredFixture = (name, input) => new Promise((resolve, reject) => {
    calls.push({ name: name.replace("setup.registered-settings.", ""), input, resolve, reject });
  });
  const last = (name) => calls.findLast((call) => call.name === name);
  const answer = async (name, value) => { last(name).resolve(value); await flush(); };
  const refuse = async (name, message = "refused") => { last(name).reject(new Error(message)); await flush(); };
  const count = (name) => calls.filter((call) => call.name === name).length;
  return { calls, last, answer, refuse, count };
}

async function mount(props) {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  let rendered;
  await act(() => { rendered = create(React.createElement(RegisteredSettingsEditor, props)); });
  const all = () => rendered.root.findAll((node) => typeof node.type === "string");
  const view = {
    rendered,
    text: () => all().map(({ props }) => [props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => all().find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    field: (label) => all().find(({ props }) => props.label === label || props.accessibilityLabel === label),
    update: (next) => act(() => rendered.update(React.createElement(RegisteredSettingsEditor, { ...props, ...next }))),
    unmount: () => act(() => rendered.unmount()),
  };
  return view;
}

test("the picker lists manager registrations with no journal agents and opens the selected one", async () => {
  const fixture = rpc();
  const view = await mount({ targetRevision: "target-1", disabled: false });
  assert.deepEqual(fixture.last("list").input, { targetRevision: "target-1" });
  await fixture.answer("list", { agents: [{ agent: DESKTOP, name: "Desktop Scout" }], truncated: false });
  const picker = view.field("Registered agent");
  assert.deepEqual(picker.props.options.map(({ label }) => label), ["Choose an agent", "Desktop Scout (d1d1d1d1)"]);
  await act(() => picker.props.onValueChange(DESKTOP));
  assert.deepEqual(fixture.last("read").input, { targetRevision: "target-1", agent: DESKTOP });
  await fixture.answer("read", summary());
  assert.equal(view.field("Registered instructions for Desktop Scout").props.value, "Desktop-created fixture");
  await view.unmount();
});

test("discovery skipped while setup is busy runs once it is idle, and reports an empty or shortened list", async () => {
  const fixture = rpc();
  const view = await mount({ targetRevision: "target-1", disabled: true });
  assert.equal(fixture.count("list"), 0);
  await view.update({ disabled: false });
  assert.equal(fixture.count("list"), 1);
  await fixture.answer("list", { agents: [], truncated: false });
  assert.match(view.text(), /No registered agents were found/);
  await act(() => view.action("Refresh registered agents").props.onPress());
  await fixture.answer("list", { agents: [{ agent: DESKTOP, name: "Desktop Scout" }], truncated: true });
  assert.match(view.text(), /Showing the first 1 registered agents/);
  await act(() => view.action("Refresh registered agents").props.onPress());
  await fixture.refuse("list");
  assert.match(view.text(), /Could not list registered agents/);
  // A failed refresh keeps the last list.
  assert.deepEqual(view.field("Registered agent").props.options.map(({ value }) => value), ["", DESKTOP]);
  await view.unmount();
});

test("settings require every field and the manager's escaped-size bound", () => {
  const clear = { runtime: "codex", model: null, effort: null, instructions: "" };
  assert.ok(contract.registeredSettings.safeParse(clear).success);
  for (const field of ["model", "effort", "instructions", "runtime"]) {
    const omitted = { ...clear };
    delete omitted[field];
    assert.ok(!contract.registeredSettings.safeParse(omitted).success, field);
  }
  // The Rust bound's boundary: 5461 U+0001 escape to exactly 32768 bytes.
  const largest = "\u0001".repeat(5461);
  assert.ok(contract.registeredSettings.safeParse({ ...clear, instructions: largest }).success);
  const over = contract.registeredSettings.safeParse({ ...clear, instructions: largest + "\u0001" });
  assert.match(over.error.issues.map(({ message }) => message).join(" "), /escaped for sending/);
});

/** Mount, discover the desktop agent and open it with `read`. */
async function opened(read) {
  const fixture = rpc();
  const view = await mount({ targetRevision: "target-1", disabled: false });
  await fixture.answer("list", { agents: [{ agent: DESKTOP, name: "Desktop Scout" }], truncated: false });
  await act(() => view.field("Registered agent").props.onValueChange(DESKTOP));
  await fixture.answer("read", read);
  return { fixture, view };
}

test("a withheld stored prompt is never sent as empty: saving needs an explicit replace or clear", async () => {
  for (const choice of ["clear", "replace"]) {
    const { fixture, view } = await opened(withheld());
    assert.match(view.text(), /Stored instructions are not shown\. The stored instructions \(40000 bytes\) cannot be shown or sent/);
    const save = () => view.action("Save and apply");
    await act(() => view.field("Registered model").props.onChangeText("synthetic-model"));
    assert.equal(save().props.disabled, true, "changing only the model cannot clear the prompt");
    assert.match(view.text(), /Enter replacement instructions or turn on Clear the stored instructions/);
    const instructions = () => view.field("Replacement instructions for Desktop Scout");
    if (choice === "clear") {
      await act(() => instructions().props.onChangeText("draft that the clear discards"));
      await act(() => view.field("Clear the stored instructions").props.onValueChange(true));
      assert.equal(instructions().props.editable, false);
      assert.equal(instructions().props.value, "");
    } else {
      await act(() => instructions().props.onChangeText("Short replacement"));
    }
    assert.equal(save().props.disabled, false);
    await act(() => save().props.onPress());
    const sent = fixture.last("apply").input;
    assert.deepEqual(sent, { targetRevision: "target-1", agent: DESKTOP, revision: "7",
      settings: settings({ model: "synthetic-model", instructions: choice === "clear" ? "" : "Short replacement" }) });
    await fixture.answer("apply", summary({ revision: "8", settings: sent.settings }));
    assert.doesNotMatch(view.text(), /not shown/);
    assert.match(view.text(), /Settings saved and applied/);
    assert.equal(view.field("Registered instructions for Desktop Scout").props.editable, true);
    await view.unmount();
  }
});

test("a conflict is final, while an unconfirmed apply retries the identical request", async () => {
  const { fixture, view } = await opened(summary());
  await act(() => view.field("Registered model").props.onChangeText("first-model"));
  await act(() => view.action("Save and apply").props.onPress());
  const first = fixture.last("apply").input;
  await fixture.refuse("apply", "lost reply");
  assert.match(view.text(), /Apply was not confirmed/);
  await act(() => view.field("Registered model").props.onChangeText("ignored-edit"));
  await act(() => view.action("Retry same apply").props.onPress());
  assert.deepEqual(fixture.last("apply").input, first);
  await fixture.refuse("apply", "Registered settings changed. Read them again before applying your changes.");
  assert.match(view.text(), /changed after you read them\. Read current settings/);
  assert.equal(view.action("Retry same apply"), undefined, "a retry cannot win a conflict");
  assert.equal(view.action("Save and apply").props.disabled, true);
  await act(() => view.action("Read current settings").props.onPress());
  await fixture.answer("read", summary({ revision: "9" }));
  assert.equal(view.action("Save and apply").props.disabled, false);
  assert.equal(fixture.count("apply"), 2);
  await view.unmount();
});

test("the list and agent choice stay put while the editor reads, saves or holds an unconfirmed apply", async () => {
  const { fixture, view } = await opened(summary());
  const locked = () => [view.field("Registered agent").props.disabled, view.action("Refresh registered agents").props.disabled];
  assert.deepEqual(locked(), [false, false]);
  await act(() => view.field("Registered model").props.onChangeText("locked-model"));
  await act(() => view.action("Save and apply").props.onPress());
  assert.deepEqual(locked(), [true, true], "a save in flight");
  await fixture.refuse("apply", "lost reply");
  assert.deepEqual(locked(), [true, true], "an unconfirmed apply keeps its retry");
  assert.equal(fixture.count("list"), 1);
  await act(() => view.action("Retry same apply").props.onPress());
  await fixture.answer("apply", summary({ revision: "8", settings: settings({ model: "locked-model" }) }));
  assert.deepEqual(locked(), [false, false]);
  // Failures are announced: the notice sits in a polite live region as error text.
  await act(() => view.action("Refresh registered agents").props.onPress());
  await fixture.refuse("list");
  const region = view.rendered.root.findAll((node) => node.type === "View" && node.props.accessibilityLiveRegion === "polite");
  assert.ok(region.some((node) => node.findAll((row) => row.type === "SettingsRow" && /Could not list/.test(row.props.error ?? "")).length));
  assert.equal(view.field("Registered instructions for Desktop Scout").props.value, "Desktop-created fixture");
  await view.unmount();
});

test("names are bounded by characters, and a buzz-agent without a model reads but must name one to save", async () => {
  const name = (length) => "🧭".repeat(length);
  const listOf = (text) => contract.registeredAgents.safeParse({ agents: [{ agent: DESKTOP, name: text }], truncated: false });
  assert.ok(listOf(name(64)).success, "64 emoji are 64 characters");
  assert.ok(!listOf(name(65)).success);
  const unnamed = summary({ settings: settings({ runtime: "buzz-agent" }) });
  assert.ok(contract.registeredSummary.safeParse(unnamed).success);
  const { view } = await opened(unnamed);
  assert.equal(view.action("Save and apply").props.disabled, true);
  await act(() => view.field("Registered model").props.onChangeText("qwen/qwen3-coder"));
  assert.equal(view.action("Save and apply").props.disabled, false);
  await view.unmount();
});
