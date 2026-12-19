import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, mock, test } from "node:test";

// Same harness as test-registered-settings.mjs: real React, Zod and plugin
// SDK; host UI components become named placeholders; useRpc calls a fixture.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");

const root = await mkdtemp(join(tmpdir(), "buzz-hosted-accounts-test-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "accounts.cjs");
const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect", "TextInput"];
await build({
  entryPoints: [fileURLToPath(new URL("./client/hosted-accounts.tsx", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
  plugins: [{ name: "host", setup(builder) {
    builder.onResolve({ filter: /^react(?:\/jsx-runtime)?$/ }, (args) => ({ path: load.resolve(args.path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(?:\/ui)?)$/ }, (args) => ({ path: args.path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: path === "react-native" ? 'export const View = "View"; export const Text = "Text"; export const Pressable = "Pressable";'
      : path.endsWith("/ui")
      ? hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n")
        + "\nexport const copyText = (text) => globalThis.__copied(text);"
      : "export function useRpc(contract) { return async (input) => contract.output.parseAsync(await globalThis.__accountsFixture(contract.name, input)); }"
        + "\nexport const openExternalUrl = (url) => globalThis.__opened(url);" }));
  } }],
});
const { HostedWorkAccounts, HostedAgentAccounts, WorkerAccountList, connectRow, connectReply, pollMs } = load(output);

const AGENT = "d1".repeat(32);
const id = (c) => `wa_${c.repeat(26)}`;
const account = (c, patch = {}) => ({ id: id(c), provider: "codex", alias: `Voltage ${c.toUpperCase()}`, org: null, status: "pending", ...patch });
const store = (accounts, patch = {}) => ({ enabled: true, revision: "4", accounts, ...patch });
const worker = (routes, pins = []) => ({ agent: AGENT, revision: "9", routes, pins, pins_truncated: false });
const flush = () => act(() => new Promise((resolve) => setImmediate(resolve)));

function rpc() {
  const calls = [];
  globalThis.__accountsFixture = (name, input) => new Promise((resolve, reject) => {
    calls.push({ name: name.replace("setup.work-accounts.", ""), input, resolve, reject });
  });
  const last = (name) => calls.findLast((call) => call.name === name);
  const answer = async (name, value) => { last(name).resolve(value); await flush(); };
  const refuse = async (name, message) => { last(name).reject(new Error(message)); await flush(); };
  return { calls, last, answer, refuse };
}

async function mount(Component, props) {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  let rendered;
  await act(() => { rendered = create(React.createElement(Component, props)); });
  const all = () => rendered.root.findAll((node) => typeof node.type === "string");
  return {
    rendered,
    text: () => all().map(({ type, props }) => [type === "Text" && props.children, props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => all().find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel
      || type === "Pressable" && props.accessibilityRole === "button" && props.accessibilityLabel === actionLabel),
    actions: (actionLabel) => all().filter(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    field: (label) => all().find(({ props }) => props.label === label),
    input: (label) => all().find(({ type, props }) => type === "TextInput" && props.accessibilityLabel === label),
    unmount: () => act(() => rendered.unmount()),
  };
}

test("the hosted list stays hidden while the manager has routing off", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "t", disabled: false });
  await fixture.answer("list", { enabled: false, revision: "", accounts: [] });
  assert.equal(view.rendered.toJSON(), null);
  await view.unmount();
});

test("connect sends only provider, name and revision, and revoke names the immutable ID", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "t", disabled: false });
  await fixture.answer("list", store([]));
  assert.match(view.text(), /No accounts yet/);
  await act(() => view.field("Provider").props.onValueChange("codex"));
  await act(() => view.field("Account name").props.onChangeText("Voltage A"));
  await act(() => view.action("Add account").props.onPress());
  assert.deepEqual(fixture.last("connect").input, { targetRevision: "t", revision: "4", provider: "codex", alias: "Voltage A" });
  await fixture.answer("connect", store([account("a", { alias: "Voltage A" })], { revision: "5" }));
  assert.ok(view.field("Codex · Voltage A"));
  // Codex has no browser sign-in while it is paused.
  assert.equal(fixture.calls.some((call) => call.name.startsWith("setup.provider.")), false);
  await act(() => view.action("Revoke Voltage A").props.onPress());
  assert.equal(fixture.last("revoke"), undefined, "revoke requires confirmation");
  await act(() => view.action("Confirm revoke Voltage A").props.onPress());
  assert.deepEqual(fixture.last("revoke").input, { targetRevision: "t", revision: "5", account: id("a") });
  await fixture.refuse("revoke", "Work accounts changed. Refresh them before trying again.");
  assert.match(view.text(), /Work accounts changed/);
  // A spoofing name is refused before any request.
  await act(() => view.field("Account name").props.onChangeText("a‮b"));
  assert.equal(view.action("Add account").props.disabled, true);
  await view.unmount();
});

test("the worker editor orders entries, saves with the revision, and shows differing pins", async () => {
  const fixture = rpc();
  const view = await mount(WorkerAccountList, { targetRevision: "t", agent: AGENT, name: "Scout", disabled: false });
  await fixture.answer("list", store([account("a", { status: "ready" }), account("b", { provider: "claude", status: "ready", org: "o" }), account("c", { status: "revoked" }), account("d", { provider: "gemini", status: "ready" })]));
  assert.deepEqual(fixture.last("show").input, { targetRevision: "t", agent: AGENT });
  const pin = { channel_id: "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10", thread_root: "f".repeat(64), provider: "claude", account: id("b") };
  await fixture.answer("show", worker([{ provider: "codex", account: id("a") }], [pin]));
  assert.match(view.text(), /1\. Codex · Voltage A/);
  assert.match(view.field("Model for entry 1").props.hint, /agent’s saved model/);
  assert.match(view.text(), /Thread ffffffff stays on Claude Code · Voltage B/);
  // Revoked accounts and listed ones are not offered.
  assert.deepEqual(view.field("Add to this list").props.options.map(({ value }) => value), ["", id("b"), id("d")]);
  assert.equal(view.action("Save account list").props.disabled, true, "nothing changed");
  await act(() => view.field("Add to this list").props.onValueChange(id("b")));
  await act(() => view.actions("Move up")[1].props.onPress());
  await act(() => view.field("Add to this list").props.onValueChange(id("d")));
  assert.match(view.text(), /1\. Claude Code · Voltage B \(ready\)[\s\S]*2\. Codex · Voltage A/);
  await act(() => view.field("Model for entry 1").props.onChangeText(" claude-opus-5-5 "));
  await act(() => view.action("Save account list").props.onPress());
  assert.deepEqual(fixture.last("assign").input, { targetRevision: "t", agent: AGENT, revision: "9",
    routes: [{ provider: "claude", account: id("b"), model: "claude-opus-5-5" }, { provider: "codex", account: id("a") }, { provider: "gemini", account: id("d") }] });
  await fixture.answer("assign", worker(fixture.last("assign").input.routes));
  assert.match(view.text(), /Account list saved/);
  // Clearing the list is an explicit save of no entries.
  for (const remove of view.actions("Remove")) await act(() => remove.props.onPress());
  await act(() => view.action("Save account list").props.onPress());
  assert.deepEqual(fixture.last("assign").input.routes, []);
  await view.unmount();
});

test("custom orders offer only compatible providers and allow repairing an old mismatch", async () => {
  const fixture = rpc();
  const view = await mount(WorkerAccountList, { targetRevision: "t", agent: AGENT, name: "Scout", disabled: false });
  await fixture.answer("list", store([account("a", { status: "ready" }), account("b", { provider: "claude", status: "ready" }),
    account("c", { status: "ready" })]));
  await fixture.answer("show", { ...worker([{ provider: "codex", account: id("a") }]), compatible_providers: ["claude", "gemini"] });
  assert.deepEqual(view.field("Add to this list").props.options.map(({ value }) => value), ["", id("b")]);
  await act(() => view.field("Add to this list").props.onValueChange(id("b")));
  assert.match(view.text(), /Remove the incompatible entry/);
  assert.equal(view.action("Save account list").props.disabled, true);
  await act(() => view.actions("Remove")[0].props.onPress());
  await act(() => view.action("Save account list").props.onPress());
  assert.deepEqual(fixture.last("assign").input.routes, [{ provider: "claude", account: id("b") }]);
  await fixture.answer("assign", worker(fixture.last("assign").input.routes));
  await view.unmount();
});

test("a list with pool selectors is shown read-only and never rewritten", async () => {
  const fixture = rpc();
  const view = await mount(WorkerAccountList, { targetRevision: "t", agent: AGENT, name: "Scout", disabled: false });
  await fixture.answer("list", store([account("a", { status: "ready" })], { pool: { tiers: [[id("a")]] } }));
  await fixture.answer("show", { ...worker([{ provider: "codex", account: id("a") }, { select: { provider: "claude" } }]),
    policy: { fallback: "pool", review_independence: "strict" } });
  assert.match(view.text(), /selects from your work account pool/);
  assert.equal(view.action("Save account list"), undefined);
  assert.equal(fixture.calls.filter((call) => call.name === "assign").length, 0);
  await view.unmount();
});

test("a hosted Claude account signs in through its runner, never through Ghost Kitchen Setup", async () => {
  const fixture = rpc();
  const claude = account("c", { provider: "claude" });
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([claude, account("a")]));
  assert.match(view.text(), /Claude Code · Voltage C \(needs sign-in\)/);
  // Codex accounts get no sign-in runner.
  assert.equal(view.action("Sign in Voltage A"), undefined);
  await act(() => view.action("Use a terminal instead").props.onPress());
  await act(() => view.action("Sign in Voltage C").props.onPress());
  assert.deepEqual(fixture.last("signin").input, { targetRevision: "r", account: id("c") });
  const token = "f".repeat(64);
  await fixture.answer("signin", { account: id("c"), state: "starting", token, port: 7681 });
  assert.equal(view.action("Sign in Voltage C").props.disabled, true);
  await act(() => view.action("Check sign-in for Voltage C").props.onPress());
  await fixture.answer("signin-status", { account: id("c"), state: "waiting", address: "10.0.0.7", port: 7681 });
  assert.match(view.text(), /buzz-claude-signin connect 10\.0\.0\.7/);
  assert.match(view.text(), new RegExp(token));
  await act(() => view.action("Check sign-in for Voltage C").props.onPress());
  await fixture.answer("signin-status", { account: id("c"), state: "ready", subscription_type: "max" });
  assert.equal(fixture.last("list").input.targetRevision, "r");
  await fixture.answer("list", store([{ ...claude, status: "ready" }, account("a")]));
  assert.match(view.text(), /Voltage C is signed in \(max\)/);
  assert.doesNotMatch(view.text(), new RegExp(token), "the token stays on screen after sign-in");
  assert.ok(view.action("Reconnect Voltage C"));
  // Nothing in any request carries a Claude credential or OAuth code.
  for (const call of fixture.calls) assert.deepEqual(Object.keys(call.input).sort(), call.name === "list" ? ["targetRevision"] : ["account", "targetRevision"]);
  await view.unmount();
});

test("a Claude sign-in can be cancelled, and refusals are shown", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
  await act(() => view.action("Manage Voltage C").props.onPress());
  await act(() => view.action("Use a terminal instead").props.onPress());
  await act(() => view.action("Reconnect Voltage C").props.onPress());
  await fixture.refuse("signin", "This Claude account's runner is in use. Sign in again when its thread ends.");
  assert.match(view.text(), /runner is in use/);
  await act(() => view.action("Reconnect Voltage C").props.onPress());
  await fixture.answer("signin", { account: id("c"), state: "starting", token: "e".repeat(64), port: 7681 });
  await act(() => view.action("Cancel sign-in for Voltage C").props.onPress());
  await fixture.answer("signin-cancel", { account: id("c"), state: "cancelled" });
  assert.match(view.text(), /sign-in for Voltage C is closed/);
  assert.equal(view.action("Cancel sign-in for Voltage C"), undefined);
  await view.unmount();
});

test("a sign-in the card stopped tracking can still be checked or cancelled", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  // As after a reload: the account needs sign-in and the card has no local sign-in state.
  await fixture.answer("list", store([account("c", { provider: "claude" })]));
  await act(() => view.action("Use a terminal instead").props.onPress());
  assert.ok(view.action("Check sign-in for Voltage C"), "Check is missing for an account that is not ready");
  assert.ok(view.action("Cancel sign-in for Voltage C"), "Cancel is missing for an account that is not ready");
  await act(() => view.action("Check sign-in for Voltage C").props.onPress());
  await fixture.answer("signin-status", { account: id("c"), state: "ready" });
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
  assert.match(view.text(), /Voltage C is signed in/);
  // A ready account hides them until a Reconnect finds an open sign-in.
  assert.equal(view.action("Check sign-in for Voltage C"), undefined);
  await act(() => view.action("Reconnect Voltage C").props.onPress());
  await fixture.refuse("signin", "A sign-in for this account is already open. Check it or cancel it first.");
  assert.match(view.text(), /already open\. Check it, or cancel it/);
  await act(() => view.action("Cancel sign-in for Voltage C").props.onPress());
  await fixture.answer("signin-cancel", { account: id("c"), state: "cancelled" });
  assert.equal(view.action("Cancel sign-in for Voltage C"), undefined);
  await view.unmount();
});

test("a revoke whose cleanup failed keeps a retry and shows its state", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
  await act(() => view.action("Manage Voltage C").props.onPress());
  await act(() => view.action("Revoke Voltage C").props.onPress());
  await act(() => view.action("Confirm revoke Voltage C").props.onPress());
  await fixture.refuse("revoke", "Work accounts were not confirmed.");
  // The card reads the accounts again: revoked, with its volume still present.
  await fixture.answer("list", store([account("c", { provider: "claude", status: "revoked", cleanup_pending: true })], { revision: "6" }));
  assert.match(view.text(), /not cleaned up yet/);
  const retry = view.action("Finish revoking Voltage C");
  assert.equal(retry.props.disabled, false);
  await act(() => retry.props.onPress());
  assert.deepEqual(fixture.last("revoke").input, { targetRevision: "r", revision: "6", account: id("c") });
  await fixture.answer("revoke", store([account("c", { provider: "claude", status: "revoked" })], { revision: "7" }));
  assert.equal(view.action("Revoked").props.disabled, true);
  await view.unmount();
});

test("a Gemini revoke whose session cleanup timed out keeps Finish revoking, also after a reload", async () => {
  const fixture = rpc();
  let view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("g", { provider: "gemini", status: "ready" })]));
  await act(() => view.action("Manage Voltage G").props.onPress());
  await act(() => view.action("Revoke Voltage G").props.onPress());
  await act(() => view.action("Confirm revoke Voltage G").props.onPress());
  await fixture.refuse("revoke", "The account is revoked, but a session that could still start on it has not stopped yet. Revoke it again to finish.");
  assert.match(view.text(), /has not stopped yet/);
  // The card reads the accounts again: revoked, with a session still being ended.
  await fixture.answer("list", store([account("g", { provider: "gemini", status: "revoked", cleanup_pending: true })], { revision: "6" }));
  assert.match(view.text(), /not cleaned up yet/);
  await view.unmount();
  // A reload reads the same marker from the manager and offers the retry.
  view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("g", { provider: "gemini", status: "revoked", cleanup_pending: true })], { revision: "6" }));
  const retry = view.action("Finish revoking Voltage G");
  assert.equal(retry.props.disabled, false);
  await act(() => retry.props.onPress());
  assert.deepEqual(fixture.last("revoke").input, { targetRevision: "r", revision: "6", account: id("g") });
  await fixture.answer("revoke", store([account("g", { provider: "gemini", status: "revoked" })], { revision: "7" }));
  assert.match(view.text(), /running sessions ended/);
  assert.equal(view.action("Revoked").props.disabled, true);
  await view.unmount();
});

const URL_FIXTURE = "https://claude.com/cai/oauth/authorize?code=true&client_id=fixture&state=s1";
const opened = [];
globalThis.__opened = async (url) => { opened.push(url); };
globalThis.__copied = async () => undefined;
const tick = async () => { mock.timers.tick(pollMs); await flush(); };

test("Add account signs a new Claude account in through the browser and a pasted code", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([account("a", { status: "ready" })]));
    // One visible Add account action, Claude by default, no name required.
    assert.equal(view.actions("Add account").length, 1);
    assert.equal(view.field("Provider").props.value, "claude");
    await act(() => view.action("Add account").props.onPress());
    assert.deepEqual(fixture.last("connect").input, { targetRevision: "r", revision: "4", provider: "claude" });
    const added = account("c", { provider: "claude", alias: "Claude Code" });
    await fixture.answer("connect", store([account("a", { status: "ready" }), added], { revision: "5" }));
    assert.deepEqual(fixture.last("setup.provider.connect").input, { targetRevision: "r", account: id("c"), provider: "claude" });
    await fixture.answer("setup.provider.connect", { account: id("c"), attempt: "pod-uid-1", state: "starting", needs_code: false });
    assert.match(view.text(), /Claude Code: Starting Claude Code sign-in/);
    assert.ok(view.action("Cancel sign-in"));
    await tick();
    await fixture.answer("setup.provider.connect-status", { account: id("c"), attempt: "pod-uid-1", state: "waiting_for_code", url: URL_FIXTURE, needs_code: true });
    await act(() => view.action("Open Claude Code sign-in").props.onPress());
    assert.deepEqual(opened, [URL_FIXTURE]);
    assert.equal(view.action("Submit code").props.disabled, true);
    await act(() => view.field("Paste code").props.onChangeText("short"));
    assert.equal(view.action("Submit code").props.disabled, true, "a partial code is not sent");
    assert.equal(view.field("Paste code").props.secureTextEntry, true);
    const code = "AbC123-xyz_9#state-42";
    await act(() => view.field("Paste code").props.onChangeText(` ${code} `));
    await act(() => view.action("Submit code").props.onPress());
    assert.deepEqual(fixture.last("setup.provider.connect-code").input, { targetRevision: "r", account: id("c"), provider: "claude", attempt: "pod-uid-1", code });
    await fixture.answer("setup.provider.connect-code", { account: id("c"), attempt: "pod-uid-1", state: "verifying", needs_code: false });
    assert.match(view.text(), /Checking the subscription/);
    assert.equal(view.field("Paste code"), undefined, "the code field is gone once sent");
    await tick();
    await fixture.answer("setup.provider.connect-status", { account: id("c"), attempt: "pod-uid-1", state: "ready", needs_code: false, subscription_type: "max" });
    await fixture.answer("list", store([account("a", { status: "ready" }), { ...added, alias: "dev@example.com", status: "ready" }], { revision: "6" }));
    assert.match(view.text(), /Claude Code · dev@example\.com \(ready\)/);
    assert.ok(view.action("Reconnect dev@example.com"));
    assert.doesNotMatch(view.text(), new RegExp(code.replace(/[#-]/g, "\\$&")), "the code never reaches the screen");
    // No more polling once ready.
    const polls = fixture.calls.length;
    await tick();
    assert.equal(fixture.calls.length, polls);
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("a browser sign-in resumes after a reload, retries after expiry, and drops a reply after cancel", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([account("c", { provider: "claude" })]));
    assert.match(view.text(), /Voltage C needs sign-in/);
    // A sign-in started before the reload is resumed, not refused.
    await act(() => view.action("Sign in Voltage C").props.onPress());
    await fixture.refuse("setup.provider.connect", "A sign-in for this account is already open. Check it or cancel it first.");
    await fixture.answer("setup.provider.connect-status", { account: id("c"), attempt: "pod-uid-1", state: "waiting_for_browser", url: URL_FIXTURE, needs_code: false });
    assert.ok(view.action("Open Claude Code sign-in"));
    assert.equal(view.field("Paste code"), undefined, "no code field until the provider asks for one");
    await tick();
    await fixture.answer("setup.provider.connect-status", { account: id("c"), attempt: "pod-uid-1", state: "expired", needs_code: false });
    assert.match(view.text(), /expired before it finished/);
    assert.equal(view.action("Cancel sign-in"), undefined);
    await act(() => view.action("Try again").props.onPress());
    await fixture.answer("setup.provider.connect", { account: id("c"), attempt: "pod-uid-2", state: "starting", needs_code: false });
    // One Cancel press during an in-flight read waits for it, then closes
    // this attempt; the read's late reply does not reopen the row.
    await tick();
    const late = fixture.last("setup.provider.connect-status");
    await act(() => view.action("Cancel sign-in").props.onPress());
    assert.equal(fixture.last("setup.provider.connect-cancel"), undefined, "cancel ran beside the read");
    late.resolve({ account: id("c"), attempt: "pod-uid-2", state: "waiting_for_browser", url: URL_FIXTURE, needs_code: false });
    await flush();
    assert.deepEqual(fixture.last("setup.provider.connect-cancel").input,
      { targetRevision: "r", account: id("c"), provider: "claude", attempt: "pod-uid-2" });
    await fixture.answer("setup.provider.connect-cancel", { account: id("c"), state: "cancelled" });
    assert.match(view.text(), /sign-in for Voltage C is closed/);
    assert.ok(view.action("Sign in Voltage C"));
    assert.equal(view.action("Open Claude Code sign-in"), undefined);
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("connectRow gives one state and one action, and only https sign-in links parse", () => {
  assert.deepEqual(connectRow("claude", false, null), { state: "idle", label: "Needs sign-in", action: "connect", cancel: false });
  assert.equal(connectRow("claude", true, null).state, "ready");
  assert.equal(connectRow("claude", false, { account: id("c"), state: "failed" }).action, "retry");
  assert.equal(connectRow("claude", false, { account: id("c"), state: "waiting" }).state, "terminal");
  assert.equal(connectRow("codex", false, { account: id("c"), state: "waiting_for_browser", url: URL_FIXTURE }).label, "Approve in the Codex sign-in page.");
  for (const url of ["http://claude.com/oauth/authorize", "https://evil.example/oauth/authorize", "https://claude.com:444/oauth/authorize", "https://u:p@claude.com/oauth/authorize", "https://claude.com/login"])
    assert.equal(connectReply.safeParse({ account: id("c"), state: "waiting_for_browser", url }).success, false, url);
  assert.equal(connectReply.safeParse({ account: id("c"), state: "waiting_for_browser", url: URL_FIXTURE }).success, true);
  // The code field needs the provider's prompt, a link and an attempt.
  assert.equal(connectRow("claude", false, { account: id("c"), attempt: "u", state: "waiting_for_code", url: URL_FIXTURE, needs_code: false }).action, "open");
  assert.equal(connectRow("claude", false, { account: id("c"), state: "waiting_for_code", url: URL_FIXTURE, needs_code: true }).action, "open");
  assert.equal(connectRow("claude", false, { account: id("c"), attempt: "u", state: "waiting_for_code", url: URL_FIXTURE, needs_code: true }).action, "paste");
  // A terminal sign-in's connect token is never passed on.
  assert.equal("token" in connectReply.parse({ account: id("c"), state: "starting", token: "f".repeat(64) }), false);
});

test("a pasted code is never sent to a replacement attempt", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([account("c", { provider: "claude" })]));
    await act(() => view.action("Sign in Voltage C").props.onPress());
    const prompt = (attempt) => ({ account: id("c"), attempt, state: "waiting_for_code", url: URL_FIXTURE, needs_code: true });
    await fixture.answer("setup.provider.connect", prompt("pod-uid-1"));
    await act(() => view.field("Paste code").props.onChangeText("code-for-attempt-one#s"));
    assert.equal(view.action("Submit code").props.disabled, false);
    // Another window replaced the attempt; its prompt looks the same.
    await tick();
    await fixture.answer("setup.provider.connect-status", prompt("pod-uid-2"));
    assert.equal(view.action("Submit code").props.disabled, true, "the old draft is still sendable");
    await act(() => view.action("Submit code").props.onPress());
    assert.equal(fixture.last("setup.provider.connect-code"), undefined);
    await act(() => view.field("Paste code").props.onChangeText("code-for-attempt-two#s"));
    await act(() => view.action("Submit code").props.onPress());
    assert.deepEqual(fixture.last("setup.provider.connect-code").input,
      { targetRevision: "r", account: id("c"), provider: "claude", attempt: "pod-uid-2", code: "code-for-attempt-two#s" });
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("a cancel that finds the login already saved shows the result instead of closing", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
    await act(() => view.action("Manage Voltage C").props.onPress());
    await act(() => view.action("Reconnect Voltage C").props.onPress());
    await fixture.answer("setup.provider.connect", { account: id("c"), attempt: "pod-uid-1", state: "verifying", needs_code: false });
    await act(() => view.action("Cancel sign-in").props.onPress());
    await fixture.answer("setup.provider.connect-cancel", { account: id("c"), attempt: "pod-uid-1", state: "ready", needs_code: false, subscription_type: "max" });
    assert.equal(fixture.last("list").input.targetRevision, "r", "the accounts are read again");
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready", alias: "new@example.invalid" })]));
    assert.match(view.text(), /Voltage C is ready \(max\)/);
    assert.doesNotMatch(view.text(), /is closed/);
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("a cancel queued behind a poll that saved the login shows the saved account", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
    await act(() => view.action("Manage Voltage C").props.onPress());
    await act(() => view.action("Reconnect Voltage C").props.onPress());
    await fixture.answer("setup.provider.connect", { account: id("c"), attempt: "pod-uid-1", state: "verifying", needs_code: false });
    await tick();
    const poll = fixture.last("setup.provider.connect-status");
    await act(() => view.action("Cancel sign-in").props.onPress());
    // The poll finalized the runner; its reply belongs to the cancelled generation.
    poll.resolve({ account: id("c"), attempt: "pod-uid-1", state: "ready", needs_code: false, subscription_type: "max" });
    await flush();
    // The manager finds the attempt gone and reports the stored account.
    await fixture.answer("setup.provider.connect-cancel", { account: id("c"), state: "ready" });
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready", alias: "new@example.invalid" })]));
    assert.match(view.text(), /Claude Code · new@example\.invalid \(ready\)/);
    assert.match(view.text(), /has ended/);
    assert.doesNotMatch(view.text(), /is closed|not cancelled/);
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("a cancel that stopped the runner reads the accounts again and says closed", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("c", { provider: "claude" })]));
  await act(() => view.action("Sign in Voltage C").props.onPress());
  await fixture.answer("setup.provider.connect", { account: id("c"), attempt: "pod-uid-1", state: "waiting_for_browser", url: URL_FIXTURE, needs_code: false });
  await act(() => view.action("Cancel sign-in").props.onPress());
  await fixture.answer("setup.provider.connect-cancel", { account: id("c"), state: "cancelled" });
  await fixture.answer("list", store([account("c", { provider: "claude" })]));
  assert.match(view.text(), /sign-in for Voltage C is closed/);
  assert.ok(view.action("Sign in Voltage C"));
  await view.unmount();
});

test("a cancelled reconnect keeps the previous login, and an ended attempt's error is not hidden", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
    await act(() => view.action("Manage Voltage C").props.onPress());
    // Reconnect, then the poll finishes the attempt as failed while Cancel waits.
    await act(() => view.action("Reconnect Voltage C").props.onPress());
    await fixture.answer("setup.provider.connect", { account: id("c"), attempt: "pod-uid-1", state: "verifying", needs_code: false });
    await tick();
    const poll = fixture.last("setup.provider.connect-status");
    await act(() => view.action("Cancel sign-in").props.onPress());
    poll.resolve({ account: id("c"), attempt: "pod-uid-1", state: "failed", needs_code: false });
    await flush();
    // The attempt is gone; the previous login is still the stored one.
    await fixture.answer("setup.provider.connect-cancel", { account: id("c"), state: "ready" });
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
    assert.match(view.text(), /has ended/);
    assert.doesNotMatch(view.text(), /is ready \(|is closed/, "a new login was implied");
    assert.ok(view.action("Reconnect Voltage C"));
    // A cancel that itself finished an attempt with an error shows it.
    await act(() => view.action("Reconnect Voltage C").props.onPress());
    await fixture.answer("setup.provider.connect", { account: id("c"), attempt: "pod-uid-2", state: "verifying", needs_code: false });
    await act(() => view.action("Cancel sign-in").props.onPress());
    await fixture.answer("setup.provider.connect-cancel", { account: id("c"), attempt: "pod-uid-2", state: "failed", needs_code: false });
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
    assert.match(view.text(), /did not confirm a subscription/);
    assert.ok(view.action("Try again"));
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("the hosted view keeps revoke with the owner key and orders an agent's accounts from the roster", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
  assert.equal(view.action("Revoke Voltage C"), undefined, "a hosted daemon offered revoke");
  assert.match(view.text(), /Revoke from Ghost Kitchen Setup on your personal host/);
  assert.ok(view.action("Add account"), "Add account is missing on the hosted daemon");
  await view.unmount();

  const subscriptions = ["a", "c"].map(key => account(key, { provider: "claude", status: "ready" }));
  const agents = await mount(HostedAgentAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("roster", { ...store(subscriptions), pool: { tiers: [] },
    workers: [{ agent: AGENT, name: "Scout", accounts: [] }], workers_truncated: false, marks_unavailable: false });
  assert.deepEqual(agents.field("Agent").props.options.map(({ label }) => label), ["Choose an agent", "Scout"]);
  await act(() => agents.field("Agent").props.onValueChange(AGENT));
  await fixture.answer("list", store(subscriptions));
  assert.deepEqual(fixture.last("show").input, { targetRevision: "r", agent: AGENT });
  await fixture.answer("show", worker([]));
  await act(() => agents.field("Add to this list").props.onValueChange(id("c")));
  await act(() => agents.action("Save account list").props.onPress());
  assert.deepEqual(fixture.last("assign").input, { targetRevision: "r", agent: AGENT, revision: "9",
    routes: [{ provider: "claude", account: id("c") }] });
  await agents.unmount();
});

// Automatic routing (client/automatic-routing.tsx), built with the same harness.
const routingOutput = join(root, "routing.cjs");
await build({
  entryPoints: [fileURLToPath(new URL("./client/automatic-routing.tsx", import.meta.url))],
  outfile: routingOutput, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
  plugins: [{ name: "host", setup(builder) {
    builder.onResolve({ filter: /^react(?:\/jsx-runtime)?$/ }, (args) => ({ path: load.resolve(args.path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(?:\/ui)?)$/ }, (args) => ({ path: args.path, namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: path === "react-native" ? 'export const View = "View"; export const Text = "Text"; export const Pressable = "Pressable";'
      : path.endsWith("/ui")
      ? hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n")
        + "\nexport const copyText = (text) => globalThis.__copied(text);"
      : "export function useRpc(contract) { return async (input) => contract.output.parseAsync(await globalThis.__accountsFixture(contract.name, input)); }"
        + "\nexport const openExternalUrl = (url) => globalThis.__opened(url);" }));
  } }],
});
const { AutomaticRouting } = load(routingOutput);
const HELPER = "e2".repeat(32), SHARED = "f3".repeat(32);
const row = (patch) => ({ agent: AGENT, name: "Scout", revision: "9", setting: "default", uses: "auto",
  provider: "claude", accounts: [id("b"), id("c")], review: false, ...patch });
const preview = (workers, patch = {}) => ({ default: "auto", default_revision: "", workers, workers_truncated: false, ...patch });
const claudeStore = () => store([account("b", { provider: "claude", status: "ready" }), account("c", { provider: "claude", status: "ready" })]);

test("automatic routing shows the default, what each agent uses, and why", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([
    row(),
    row({ agent: HELPER, name: "Helper", revision: "3", uses: "developer", provider: undefined, accounts: [], reason: "cleared_list", review: true }),
    row({ agent: SHARED, name: "Greeter", revision: "4", setting: "custom", uses: "custom", provider: undefined, accounts: [id("c")] }),
  ]));
  assert.equal(view.action("Save default"), undefined);
  const text = view.text();
  assert.match(text, /Scout: all ready Claude Code accounts: Voltage B, Voltage C/);
  assert.match(text, /Helper: developer profile \(review\)/);
  assert.match(text, /earlier Ghost Kitchen Setup cleared this agent's custom list/);
  assert.match(text, /Greeter: custom order: Voltage C/);
  await act(() => view.action("Edit routing").props.onPress());
  assert.equal(view.field("Default for agents without their own setting").props.value, "auto");
  // Nothing to apply until the owner chooses.
  assert.equal(view.action("Save default").props.disabled, true);
  assert.equal(view.action("Apply to Scout").props.disabled, true);
  await view.unmount();
});

test("the owner sets the default and one agent's setting with their revisions", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([row(), row({ agent: HELPER, name: "Helper", revision: "3", setting: "custom", uses: "custom", accounts: [id("c")] })]));
  await act(() => view.action("Edit routing").props.onPress());
  await act(() => view.field("Default for agents without their own setting").props.onValueChange("off"));
  await act(() => view.action("Save default").props.onPress());
  assert.deepEqual(fixture.last("set-default").input, { targetRevision: "t", revision: "", default: "off" });
  await fixture.answer("set-default", { default: "off", default_revision: "5" });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([row({ uses: "developer", accounts: [], provider: undefined, reason: "owner_off" })], { default: "off", default_revision: "5" }));
  assert.match(view.text(), /Default saved: Developer profile/);
  assert.match(view.text(), /Your default is the developer profile/);
  // This agent opts in by itself.
  await act(() => view.field("Routing for Scout").props.onValueChange("auto"));
  assert.match(view.action("Apply to Scout").props.label, /Apply use all ready accounts to Scout/);
  await act(() => view.action("Apply to Scout").props.onPress());
  assert.deepEqual(fixture.last("set-mode").input, { targetRevision: "t", agent: AGENT, revision: "9", mode: "auto" });
  await fixture.refuse("set-mode", "Work accounts changed. Refresh and review before retrying.");
  assert.match(view.text(), /Work accounts changed/);
  // A saved setting whose preview the manager could not read is still saved.
  await act(() => view.action("Apply to Scout").props.onPress());
  await fixture.answer("set-mode", { worker: row({ setting: "auto", uses: "unknown", accounts: [], provider: undefined, reason: "preview_unavailable", revision: "10" }) });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([row({ setting: "auto", revision: "10" })], { default: "off", default_revision: "5" }));
  assert.match(view.text(), /Scout: Use all ready accounts saved\./);
  await view.unmount();
});

test("replacing a custom order says so, and an older manager is explained", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([row({ setting: "custom", uses: "custom", accounts: [id("c")] })]));
  await act(() => view.action("Edit routing").props.onPress());
  assert.equal(view.field("Routing for Scout").props.options[0].label, "Custom order (current)");
  await act(() => view.field("Routing for Scout").props.onValueChange("off"));
  assert.match(view.action("Apply to Scout").props.label, /This replaces its custom order/);
  await view.unmount();

  const older = rpc();
  const view2 = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await older.answer("list", claudeStore());
  await older.refuse("routing", "The work account request is invalid.");
  assert.match(view2.text(), /cannot route agents automatically yet/);
  assert.equal(view2.field("Default for agents without their own setting"), undefined);
  assert.match(view2.text(), /A confirmed empty order uses the developer profile/);
  await act(() => view2.action("Refresh routing").props.onPress());
  await older.answer("list", claudeStore());
  await older.answer("routing", preview([row({ uses: "unknown" })]));
  assert.match(view2.text(), /Scout: assignment unavailable/);
  assert.doesNotMatch(view2.text(), /request is invalid|older manager/);
  await view2.unmount();

  // A refused preview is not proof that the manager lacks support.
  const off = rpc();
  const view3 = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await off.answer("list", { enabled: false, revision: "", accounts: [] });
  await off.refuse("routing", "Work account routing is not enabled on this Sandbox manager.");
  assert.ok(view3.action("Refresh routing"));
  assert.equal(view3.action("Edit routing"), undefined);
  await view3.unmount();

  // Routing off on a manager with automatic routing: a stopped agent can
  // still choose the developer profile; the default cannot change.
  const recovery = rpc();
  const view4 = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await recovery.answer("list", { enabled: false, revision: "", accounts: [] });
  await recovery.refuse("routing", "Temporary read failure");
  assert.match(view4.text(), /Temporary read failure/);
  await act(() => view4.action("Refresh routing").props.onPress());
  await recovery.answer("list", { enabled: false, revision: "", accounts: [] });
  await recovery.answer("routing", preview([row({ reason: "routing_disabled" })]));
  assert.doesNotMatch(view4.text(), /Temporary read failure/);
  assert.match(view4.text(), /Work account routing is off on this Sandbox manager/);
  assert.match(view4.text(), /launches stop/);
  await act(() => view4.action("Edit routing").props.onPress());
  assert.equal(view4.action("Save default").props.disabled, true);
  assert.deepEqual(view4.field("Routing for Scout").props.options.map(option => option.value), ["off"]);
  await act(() => view4.field("Routing for Scout").props.onValueChange("off"));
  await act(() => view4.action("Apply to Scout").props.onPress());
  assert.deepEqual(recovery.last("set-mode").input, { targetRevision: "t", agent: AGENT, revision: "9", mode: "off" });
  await view4.unmount();
});

// Subscription tokens for the hosted Paseo assistant. The shared contract is
// built on its own, with the real plugin SDK and Zod.
const contractOutput = join(root, "contract.cjs");
await build({
  entryPoints: [fileURLToPath(new URL("./shared/hosted-accounts.ts", import.meta.url))],
  outfile: contractOutput, bundle: true, platform: "node", format: "cjs",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
});
const contract = load(contractOutput);
const CLAUDE_TOKEN = "sk-ant-oat01-Fixture_Token-Abc123";
const CODEX_TOKEN = "at-eyJ.fixture_token-9";
const DELIVERY = `${contract.tokenRefusals.delivery} Retry to update it.`;

test("account rows parse with and without token, and the token is only a flag", () => {
  const row = account("a", { provider: "claude", status: "ready" });
  assert.equal(contract.hostedAccounts.parse(store([row])).accounts[0].token, undefined, "an older manager omits it");
  assert.equal(contract.hostedAccounts.parse(store([{ ...row, token: true }])).accounts[0].token, true);
  assert.equal(contract.hostedAccounts.safeParse(store([{ ...row, token: CLAUDE_TOKEN }])).success, false, "a reply carried a token");
  assert.equal(contract.rosterAccounts.parse({ ...store([{ ...row, token: false }]), workers: [], workers_truncated: false, marks_unavailable: false }).accounts[0].token, false);
});

test("a token is checked against its provider before any request", () => {
  const claude = contract.tokenFor("claude"), codex = contract.tokenFor("codex");
  assert.equal(claude.parse(` ${CLAUDE_TOKEN}\n`), CLAUDE_TOKEN, "a pasted line break is trimmed");
  assert.equal(codex.parse(CODEX_TOKEN), CODEX_TOKEN);
  for (const [schema, token, reason] of [
    [claude, CODEX_TOKEN, "another provider's token"], [codex, CLAUDE_TOKEN, "another provider's token"],
    [claude, "sk-ant-api03-abc", "an API key"], [claude, "sk-ant-oat01-", "a prefix only"], [codex, "at-", "a prefix only"],
    [claude, "sk-ant-oat01-a b", "inner whitespace"], [codex, "at-a\nb", "a line break"], [claude, "sk-ant-oat01-a.b", "a character the manager refuses"],
    [codex, `at-${"a".repeat(contract.maxTokenLength - 2)}`, "more than 8192 characters"], [codex, "", "nothing"],
  ]) assert.equal(schema.safeParse(token).success, false, reason);
  assert.match(claude.safeParse("sk-ant-oat01-a b").error.issues[0].message, /without spaces/);
  assert.match(claude.safeParse(CODEX_TOKEN).error.issues[0].message, /claude setup-token/);
  assert.equal(codex.safeParse(`at-${"a".repeat(contract.maxTokenLength - 3)}`).success, true);
  assert.equal(contract.takesToken("gemini"), false);
  // The RPC input takes either provider's token, or null to remove it.
  const input = contract.hostedSetToken.input;
  const base = { targetRevision: "t", revision: "4", account: id("a") };
  for (const token of [CLAUDE_TOKEN, CODEX_TOKEN, null]) assert.equal(input.safeParse({ ...base, token }).success, true, String(token));
  for (const token of ["sk-ant-api03-abc", "", undefined]) assert.equal(input.safeParse({ ...base, token }).success, false, String(token));
  assert.equal(input.safeParse({ ...base, revision: "", token: null }).success, false, "a revision is required");
});

test("an account is used in Paseo with a pasted token and removed again", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" }), account("g", { provider: "gemini", status: "ready" }),
    account("x", { provider: "claude", status: "revoked" })]));
  await act(() => view.action("Manage Voltage C").props.onPress());
  await act(() => view.action("Manage Voltage G").props.onPress());
  assert.equal(view.field("Paseo for Voltage C: on"), undefined);
  assert.match(view.text(), /claude setup-token/);
  // Gemini and revoked accounts have no token.
  assert.equal(view.rendered.root.findAll((node) => node.type === "TextInput" && node.props.secureTextEntry).length, 1);
  const field = () => view.input("Claude subscription token from claude setup-token for Voltage C");
  assert.equal(field().props.secureTextEntry, true);
  assert.equal(view.action("Remove Voltage C from Paseo"), undefined, "Remove before a token is set");
  // One owner per label: the visible label is hidden from screen readers.
  const labels = view.rendered.root.findAll((node) => node.type === "Text" && node.props.children === "Claude subscription token from claude setup-token");
  assert.equal(labels.length, 1);
  assert.equal(labels[0].props["aria-hidden"], true);
  assert.equal(view.action("Use Voltage C in Paseo").props.disabled, true);
  await act(() => field().props.onChangeText(CODEX_TOKEN));
  assert.match(view.rendered.root.findByProps({ accessibilityRole: "alert" }).props.children, /sk-ant-oat01-/);
  assert.equal(view.action("Use Voltage C in Paseo").props.disabled, true);
  await act(() => field().props.onChangeText(` ${CLAUDE_TOKEN} `));
  await act(() => view.action("Use Voltage C in Paseo").props.onPress());
  assert.deepEqual(fixture.last("set-token").input, { targetRevision: "r", revision: "4", account: id("c"), token: CLAUDE_TOKEN });
  assert.equal(field().props.value, "", "the field is cleared before the reply");
  assert.equal(field().props.editable, false, "the field stays locked while the request runs");
  await fixture.answer("set-token", store([account("c", { provider: "claude", status: "ready", token: true })], { revision: "5" }));
  assert.match(view.text(), /Paseo for Voltage C: on/);
  assert.match(view.text(), /choose Personal assistant \(Claude · Voltage C\)/);
  assert.doesNotMatch(view.text(), /Fixture_Token/, "the token reached the screen");
  await act(() => view.action("Remove Voltage C from Paseo").props.onPress());
  assert.deepEqual(fixture.last("set-token").input, { targetRevision: "r", revision: "5", account: id("c"), token: null });
  await fixture.answer("set-token", store([account("c", { provider: "claude", status: "ready" })], { revision: "6" }));
  assert.equal(view.field("Paseo for Voltage C: on"), undefined);
  assert.match(view.text(), /stays valid until you revoke it at claude\.ai/);
  await view.unmount();
});

test("Enter in the token field sends it like the button, on the hosted daemon too", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await fixture.answer("list", store([account("a", { status: "ready" })]));
  await act(() => view.action("Manage Voltage A").props.onPress());
  const field = () => view.input("ChatGPT workspace access token for Voltage A");
  assert.match(view.text(), /ChatGPT workspace access token/);
  // Enter with an invalid token sends nothing.
  await act(() => field().props.onChangeText("at-"));
  await act(() => field().props.onSubmitEditing());
  assert.equal(fixture.last("set-token"), undefined);
  await act(() => field().props.onChangeText(CODEX_TOKEN));
  await act(() => field().props.onSubmitEditing());
  assert.deepEqual(fixture.last("set-token").input, { targetRevision: "r", revision: "4", account: id("a"), token: CODEX_TOKEN });
  assert.equal(field().props.value, "");
  // A second Enter while the request runs sends nothing more.
  await act(() => field().props.onSubmitEditing());
  assert.equal(fixture.calls.filter((call) => call.name === "set-token").length, 1);
  await fixture.answer("set-token", store([account("a", { status: "ready", token: true })], { revision: "5" }));
  assert.match(view.text(), /Personal assistant \(ChatGPT · Voltage A\)/);
  assert.match(view.text(), /about a minute/);
  // The account can go on hold while a replacement is in flight.
  await act(() => field().props.onChangeText(CODEX_TOKEN));
  await act(() => field().props.onSubmitEditing());
  await fixture.answer("set-token", store([account("a", { status: "on_hold", token: true })], { revision: "6" }));
  assert.match(view.text(), /Paused while this account is on hold/);
  assert.doesNotMatch(view.text(), /about a minute/);
  await view.unmount();
});

test("a token the daemon did not receive keeps a Retry of the same request", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })]));
  await act(() => view.action("Manage Voltage C").props.onPress());
  await act(() => view.input("Claude subscription token from claude setup-token for Voltage C").props.onChangeText(CLAUDE_TOKEN));
  await act(() => view.action("Use Voltage C in Paseo").props.onPress());
  const sent = fixture.last("set-token").input;
  await fixture.refuse("set-token", `Request failed: ${DELIVERY} requestType=plugin.rpc.invoke.request code=handler_error`);
  assert.match(view.text(), /token is saved, but your hosted Paseo daemon was not updated/);
  // The card reads the accounts again: the token is stored at a new revision.
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready", token: true })], { revision: "5" }));
  assert.equal(view.input("Claude subscription token from claude setup-token for Voltage C").props.value, "", "the field kept the token");
  const retry = () => view.action("Retry Paseo update for Voltage C");
  await act(() => retry().props.onPress());
  assert.deepEqual(fixture.last("set-token").input, sent, "Retry changed the request");
  // A retry that fails again for another reason keeps Retry.
  await fixture.refuse("set-token", "Work accounts were not confirmed. Refresh them before retrying.");
  assert.ok(retry());
  assert.doesNotMatch(view.text(), /paste it again/);
  await act(() => retry().props.onPress());
  assert.deepEqual(fixture.last("set-token").input, sent);
  await fixture.answer("set-token", store([account("c", { provider: "claude", status: "ready", token: true })], { revision: "5" }));
  assert.equal(retry(), undefined);
  assert.match(view.text(), /Allow about a minute for Voltage C to appear/);
  // A removal the daemon did not receive says the daemon can still use the token.
  await act(() => view.action("Remove Voltage C from Paseo").props.onPress());
  await fixture.refuse("set-token", `Request failed: ${DELIVERY} requestType=plugin.rpc.invoke.request code=handler_error`);
  assert.match(view.text(), /removed, but your hosted Paseo daemon was not updated and can still use it/);
  await fixture.answer("list", store([account("c", { provider: "claude", status: "ready" })], { revision: "6" }));
  assert.equal(view.action("Remove Voltage C from Paseo"), undefined);
  await act(() => retry().props.onPress());
  assert.deepEqual(fixture.last("set-token").input, { targetRevision: "r", revision: "5", account: id("c"), token: null });
  await fixture.answer("set-token", store([account("c", { provider: "claude", status: "ready" })], { revision: "6" }));
  assert.equal(retry(), undefined);
  await view.unmount();
});

test("an older manager and a conflict are explained, and the token is not kept", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([account("a", { status: "ready" })]));
  await act(() => view.action("Manage Voltage A").props.onPress());
  const field = () => view.input("ChatGPT workspace access token for Voltage A");
  await act(() => field().props.onChangeText(CODEX_TOKEN));
  await act(() => view.action("Use Voltage A in Paseo").props.onPress());
  await fixture.refuse("set-token", contract.tokenRefusals.unsupported);
  assert.match(view.text(), /cannot use accounts in Paseo yet/);
  assert.match(view.text(), /paste it again/);
  assert.equal(field().props.value, "");
  assert.equal(view.action("Retry Paseo update for Voltage A"), undefined, "Retry for a refused request");
  await act(() => field().props.onChangeText(CODEX_TOKEN));
  await act(() => view.action("Use Voltage A in Paseo").props.onPress());
  await fixture.refuse("set-token", "Work accounts changed. Refresh them before trying again.");
  assert.match(view.text(), /Work accounts changed/);
  assert.equal(view.action("Retry Paseo update for Voltage A"), undefined);
  assert.equal(view.action("Refresh accounts").props.disabled, false);
  await view.unmount();
});

test("account load can recover and a second Claude subscription keeps its own sign-in", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "t", disabled: false });
  await fixture.refuse("list", "Register an agent from Ghost Kitchen Setup on your personal host first, so the manager can confirm this daemon's delegation.");
  assert.match(view.text(), /Register an agent from Ghost Kitchen Setup on your personal host first/);
  await act(() => view.action("Refresh accounts").props.onPress());
  const first = account("a", { provider: "claude", status: "ready" });
  await fixture.answer("list", store([first]));
  assert.doesNotMatch(view.text(), /Register an agent/);
  assert.match(view.text(), /Ready for workers · Voltage A/);
  await act(() => view.action("Add account").props.onPress());
  const second = account("b", { provider: "claude" });
  await fixture.answer("connect", store([first, second], { revision: "5" }));
  assert.equal(fixture.last("setup.provider.connect").input.account, second.id);
  await fixture.refuse("setup.provider.connect", "Unavailable");
  assert.ok(view.action("Sign in Voltage B"));
  await act(() => view.action("Manage Voltage A").props.onPress());
  assert.ok(view.action("Reconnect Voltage A"));
  assert.equal(view.actions("Add account").length, 1);
  assert.match(view.text(), /Select Sign in to retry/);
  await act(() => view.action("Refresh accounts").props.onPress());
  const subscriptions = [first, { ...second, status: "ready" }];
  await fixture.answer("list", store(subscriptions, { revision: "6" }));
  assert.match(view.text(), /Ready for workers · Voltage A, Voltage B/);
  await view.unmount();

  const routes = await mount(HostedAgentAccounts, { targetRevision: "t", disabled: false });
  await fixture.answer("roster", { ...store(subscriptions), pool: { tiers: [] },
    workers: [{ agent: AGENT, name: "Scout", accounts: [] }], workers_truncated: false, marks_unavailable: false });
  await act(() => routes.field("Agent").props.onValueChange(AGENT));
  await fixture.answer("list", store(subscriptions));
  await fixture.answer("show", worker([]));
  await act(() => routes.field("Add to this list").props.onValueChange(second.id));
  await act(() => routes.action("Save account list").props.onPress());
  assert.deepEqual(fixture.last("assign").input.routes, [{ provider: "claude", account: second.id }]);
  await routes.unmount();
});

test("Setup reads accounts before routing and hides stale assignments after a refresh", async () => {
  const fixture = rpc();
  const props = { targetRevision: "t", disabled: false };
  const view = await mount(HostedWorkAccounts, { ...props,
    children: snapshot => React.createElement(AutomaticRouting, { ...props, snapshot }) });
  assert.deepEqual(fixture.calls.map(call => call.name), ["list"]);
  await fixture.answer("list", claudeStore());
  assert.deepEqual(fixture.calls.map(call => call.name), ["list", "routing"]);
  await fixture.answer("routing", preview([row()]));
  assert.match(view.text(), /Scout: all ready/);
  await act(() => view.action("Refresh accounts").props.onPress());
  await fixture.answer("list", store([]));
  assert.doesNotMatch(view.text(), /Scout: all ready/);
  assert.match(view.text(), /Accounts changed/);
  await act(() => view.action("Refresh routing").props.onPress());
  await fixture.answer("list", store([]));
  await fixture.answer("routing", preview([row({ uses: "developer", accounts: [] })]));
  assert.match(view.text(), /Scout: developer profile/);
  await view.unmount();
});

test("an open order keeps its draft and follows account readiness and choices", async () => {
  const fixture = rpc();
  const a = account("a", { provider: "claude", status: "ready" });
  const b = account("b", { provider: "claude", status: "ready" });
  const props = { targetRevision: "t", agent: AGENT, name: "Scout", disabled: false };
  const view = await mount(WorkerAccountList, { ...props, snapshot: store([a]) });
  await fixture.answer("show", worker([{ provider: "claude", account: a.id }]));
  await act(() => view.field("Model for entry 1").props.onChangeText("custom-model"));
  assert.match(view.text(), /Saved order · Claude Code · Voltage A \(ready\)/);
  await act(() => view.rendered.update(React.createElement(WorkerAccountList, {
    ...props, snapshot: store([{ ...a, status: "revoked" }, b]),
  })));
  assert.match(view.text(), /Saved order · Claude Code · Voltage A \(revoked\)/);
  assert.equal(view.field("Add to this list").props.options[1].value, b.id);
  for (const accounts of [[b], ...["pending", "on_hold", "revoked"].map(status => [{ ...a, status }, b])]) {
    await act(() => view.rendered.update(React.createElement(WorkerAccountList, { ...props, snapshot: store(accounts) })));
    assert.equal(view.action("Save account list").props.disabled, true);
    await act(() => view.action("Save account list").props.onPress());
    assert.ok(!fixture.calls.some(call => call.name === "assign"));
  }
  await act(() => view.rendered.update(React.createElement(WorkerAccountList, { ...props, snapshot: store([a, b]) })));
  assert.equal(view.action("Save account list").props.disabled, false);
  assert.equal(fixture.calls.filter(call => call.name === "show").length, 1);
  await view.unmount();
});

test("routing retains unsaved choices but cannot apply them while routing is off", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  const read = async enabled => {
    await fixture.answer("list", enabled ? claudeStore() : { enabled, revision: "", accounts: [] });
    await fixture.answer("routing", preview([row()]));
  };
  await read(true);
  await act(() => view.action("Edit routing").props.onPress());
  await act(() => view.field("Routing for Scout").props.onValueChange("auto"));
  await act(() => view.field("Default for agents without their own setting").props.onValueChange("off"));
  await act(() => view.action("Refresh routing").props.onPress());
  await fixture.answer("list", { enabled: false, revision: "", accounts: [] });
  await fixture.refuse("routing", "Routing is unavailable");
  assert.equal(view.action("Apply to Scout"), undefined);
  await act(() => view.action("Refresh routing").props.onPress());
  await read(false);
  for (const label of ["Apply to Scout", "Save default"]) {
    assert.equal(view.action(label).props.disabled, true);
    await act(() => view.action(label).props.onPress());
  }
  assert.ok(!fixture.calls.some(call => call.name.startsWith("set-")));
  await act(() => view.action("Refresh routing").props.onPress());
  await read(true);
  assert.equal(view.field("Routing for Scout").props.value, "auto");
  assert.equal(view.field("Default for agents without their own setting").props.value, "off");
  await view.unmount();
});

test("a disabled roster between account reads can recover on the same connection", async () => {
  const fixture = rpc();
  const props = { targetRevision: "t", disabled: false, snapshot: claudeStore() };
  const view = await mount(HostedAgentAccounts, props);
  const roster = { enabled: false, revision: "", accounts: [], workers: [], workers_truncated: false, marks_unavailable: false };
  await fixture.answer("roster", roster);
  assert.ok(view.action("Refresh agents"));
  await act(() => view.rendered.update(React.createElement(HostedAgentAccounts, {
    ...props, snapshot: store([], { enabled: false }),
  })));
  await act(() => view.rendered.update(React.createElement(HostedAgentAccounts, props)));
  assert.equal(fixture.calls.filter(c => c.name === "roster").length, 2);
  await fixture.answer("roster", { ...roster, enabled: true, workers: [{ agent: AGENT, name: "Scout", accounts: [] }] });
  assert.equal(view.field("Agent").props.options[1].value, AGENT);
  await view.unmount();
});

test("the hosted Codex form has one inset, wrapping token prompt beside the save button", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await fixture.answer("list", store([account("a", { alias: "Codex" })]));
  await act(() => view.field("Provider").props.onValueChange("codex"));
  assert.equal(view.action("Add account").props.disabled, true);
  assert.match(view.action("Add account").props.label, /different name/);
  assert.match(view.text(), /ChatGPT workspace access token/);
  assert.equal(view.text().match(/token/gi).length, 1);
  assert.doesNotMatch(view.text(), /already in use|Paseo for Codex: off|Codex · Codex/);
  const field = view.input("ChatGPT workspace access token for Codex");
  const save = view.action("Use Codex in Paseo");
  assert.equal(save.parent, field.parent);
  assert.equal(field.parent.props.style.flexWrap, "wrap");
  const group = field.parent.parent.props.style;
  assert.ok(group.paddingHorizontal > 0 && group.paddingBottom > 0 && group.gap > 0);
  assert.equal(Object.assign({}, ...field.props.style).minWidth, 0);
  assert.equal(field.props.secureTextEntry, true);
  assert.equal(save.props.accessibilityState.disabled, true);
  await act(() => field.props.onChangeText(CODEX_TOKEN));
  assert.equal(save.props.accessibilityState.disabled, false);
  await act(() => save.props.onPress());
  assert.deepEqual(fixture.last("set-token").input, { targetRevision: "r", revision: "4", account: id("a"), token: CODEX_TOKEN });
  assert.equal(field.props.value, "");
  await fixture.answer("set-token", store([account("a", { alias: "Codex", token: true })], { revision: "5" }));
  assert.ok(view.action("Replace token for Codex"));
  assert.equal(view.text().match(/choose Personal assistant/g).length, 1);
  await view.unmount();
});

test("two Codex subscriptions use independent Paseo tokens without changing worker readiness", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  const claude = account("c", { provider: "claude", status: "ready" });
  const first = account("a", { token: true }), second = account("b");
  await fixture.answer("list", store([claude, first]));
  await act(() => view.field("Provider").props.onValueChange("codex"));
  assert.doesNotMatch(view.action("Add account").props.label, /token/);
  assert.doesNotMatch(view.text(), /sign-in not enrolled|not available yet/);
  await act(() => view.field("Account name").props.onChangeText("Voltage A"));
  assert.equal(view.action("Add account").props.disabled, true);
  assert.match(view.field("Account name").props.error, /already in use/);
  await act(() => view.action("Add account").props.onPress());
  assert.equal(fixture.last("connect"), undefined);
  await act(() => view.field("Account name").props.onChangeText("Voltage B"));
  await act(() => view.action("Add account").props.onPress());
  await fixture.answer("connect", store([claude, first, second], { revision: "5" }));
  assert.equal(fixture.last("setup.provider.connect"), undefined);
  await act(() => view.input("ChatGPT workspace access token for Voltage B").props.onChangeText(CODEX_TOKEN));
  await act(() => view.input("ChatGPT workspace access token for Voltage B").props.onSubmitEditing());
  assert.deepEqual(fixture.last("set-token").input, { targetRevision: "r", revision: "5", account: second.id, token: CODEX_TOKEN });
  await fixture.answer("set-token", store([claude, first, { ...second, token: true }], { revision: "6" }));
  assert.ok(view.action("Remove Voltage A from Paseo"));
  assert.ok(view.action("Remove Voltage B from Paseo"));
  assert.ok(view.field("Ready for workers · Voltage C"));
  assert.ok(view.field("Codex · Voltage B (Paseo assistant only)"));
  assert.ok(view.text().indexOf("Codex · Voltage B") < view.text().indexOf("Claude Code · Voltage C"));
  assert.doesNotMatch(view.text(), /Enroll its sign-in|sign-in not enrolled|not available yet/);
  assert.ok(!view.text().includes(CODEX_TOKEN));
  await view.unmount();
});

test("existing same-name Codex rows can be distinguished and renamed without adding or revoking", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  const a = account("a", { alias: "Codex" }), b = account("b", { alias: "Codex" });
  await fixture.answer("list", store([a, b]));
  await act(() => view.field("Provider").props.onValueChange("codex"));
  assert.equal(view.action("Add account").props.disabled, true, "an empty alias would create a third Codex");
  assert.ok(view.action("Revoke Codex · aaaaaaaa"));
  assert.ok(view.action("Revoke Codex · bbbbbbbb"));
  await act(() => view.field("New name for Codex · bbbbbbbb").props.onChangeText("Second"));
  await act(() => view.action("Rename Codex · bbbbbbbb").props.onPress());
  assert.deepEqual(fixture.last("rename").input, { targetRevision: "r", revision: "4", account: b.id, alias: "Second" });
  await fixture.answer("rename", store([a, { ...b, alias: "Second" }], { revision: "5" }));
  assert.ok(view.input("ChatGPT workspace access token for Codex"));
  assert.ok(view.input("ChatGPT workspace access token for Second"));
  assert.deepEqual(fixture.calls.map(c => c.name), ["list", "rename"]);
  await view.unmount();
});

test("the owner can enable only a saved Codex token for workers without sending it again", async () => {
  const fixture = rpc();
  const a = account("a", { token: true }), b = account("b", { token: true });
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([a, b, account("c")]));
  assert.equal(view.action("Use Voltage C for workers"), undefined);
  const button = () => view.action("Use Voltage B for workers");
  await act(() => view.input("ChatGPT workspace access token for Voltage B").props.onChangeText(CODEX_TOKEN));
  assert.equal(button(), undefined, "a draft must not authorize the old token");
  await act(() => view.input("ChatGPT workspace access token for Voltage B").props.onChangeText(""));
  await act(() => button().props.onPress());
  assert.deepEqual(fixture.last("enable-codex").input, { targetRevision: "r", revision: "4", account: b.id });
  await fixture.refuse("enable-codex", "Work accounts changed. Refresh them before trying again.");
  assert.match(view.text(), /Work accounts changed/);
  await act(() => button().props.onPress());
  await fixture.answer("enable-codex", store([a, { ...b, status: "ready" }], { revision: "5" }));
  assert.ok(view.field("Ready for workers · Voltage B"));
  // Enabling an existing pending Codex account keeps its card open so the confirmation notice stays visible.
  assert.match(view.text(), /Voltage B is ready for Codex workers/);
  assert.ok(view.action("Hide Voltage B"));
  assert.ok(view.action("Use Voltage A for workers"));
  assert.equal(button(), undefined);
  assert.equal(fixture.last("set-token"), undefined);
  await view.unmount();
  const hosted = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await fixture.answer("list", store([a]));
  assert.equal(hosted.action("Use Voltage A for workers"), undefined);
  assert.match(hosted.text(), /Enable Voltage A for workers.*personal host/);
  await hosted.unmount();
});

test("the owner can enable a saved Claude token for concurrent workers on pending and legacy ready accounts", async () => {
  const fixture = rpc();
  const pendingClaude = account("a", { provider: "claude", status: "pending", token: true });
  const legacyReady = account("b", { provider: "claude", status: "ready", token: true });
  const alreadyToken = account("c", { provider: "claude", status: "ready", token: true, worker_token: true });
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
  await fixture.answer("list", store([pendingClaude, legacyReady, alreadyToken]));
  const pendingBtn = view.action("Use Voltage A for workers");
  assert.ok(pendingBtn);
  await act(() => pendingBtn.props.onPress());
  assert.deepEqual(fixture.last("enable-claude").input, { targetRevision: "r", revision: "4", account: pendingClaude.id });
  await fixture.answer("enable-claude", store([{ ...pendingClaude, status: "ready", worker_token: true }, legacyReady, alreadyToken], { revision: "5" }));
  assert.match(view.text(), /Voltage A is ready for concurrent Claude workers/);
  assert.equal(view.action("Use Voltage A for workers"), undefined);
  // Expand the legacy PVC-backed ready account to upgrade it in place.
  await act(() => view.action("Manage Voltage B").props.onPress());
  const upgradeBtn = view.action("Use Voltage B for workers");
  assert.ok(upgradeBtn);
  await act(() => upgradeBtn.props.onPress());
  assert.deepEqual(fixture.last("enable-claude").input, { targetRevision: "r", revision: "5", account: legacyReady.id });
  await fixture.answer("enable-claude", store([{ ...pendingClaude, status: "ready", worker_token: true }, { ...legacyReady, worker_token: true }, alreadyToken], { revision: "6" }));
  assert.equal(view.action("Use Voltage B for workers"), undefined);
  // Already token-backed Claude account shows no enable button.
  await act(() => view.action("Manage Voltage C").props.onPress());
  assert.equal(view.action("Use Voltage C for workers"), undefined);
  assert.match(view.text(), /run concurrently without a volume lock/);
  await view.unmount();
  const hosted = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await fixture.answer("list", store([pendingClaude]));
  assert.equal(hosted.action("Use Voltage A for workers"), undefined);
  assert.match(hosted.text(), /Enable Voltage A for workers.*personal host/);
  await hosted.unmount();
});

test("ready accounts collapse behind Manage while pending accounts stay open, revoke requires confirmation, and Gemini enroll command copies", async () => {
  const fixture = rpc();
  const copied = [];
  globalThis.__copied = async (text) => { copied.push(text); };
  let changed = 0;
  const readyClaude = account("a", { provider: "claude", status: "ready", token: true });
  const pendingGemini = account("g", { provider: "gemini", status: "pending" });
  const view = await mount(HostedWorkAccounts, {
    targetRevision: "r", disabled: false, onAccountsChanged: () => { changed++; },
  });
  await fixture.answer("list", store([readyClaude, pendingGemini]));
  // Healthy ready account starts collapsed with Paseo indicator; pending Gemini stays open.
  assert.ok(view.action("Manage Voltage A"));
  assert.match(view.text(), /Claude Code · Voltage A \(ready\) · Paseo on/);
  assert.equal(view.action("Reconnect Voltage A"), undefined);
  assert.equal(view.action("Revoke Voltage A"), undefined);
  assert.ok(view.action("Copy enroll command"));
  await act(() => view.action("Copy enroll command").props.onPress());
  assert.deepEqual(copied, ["buzz paseo work-accounts enroll-gemini"]);
  // Expanding reveals Revoke, which requires explicit confirmation before any RPC.
  await act(() => view.action("Manage Voltage A").props.onPress());
  assert.ok(view.action("Hide Voltage A"));
  await act(() => view.action("Revoke Voltage A").props.onPress());
  assert.equal(fixture.last("revoke"), undefined);
  assert.match(view.text(), /Running sessions end immediately/);
  await act(() => view.action("Cancel revoke").props.onPress());
  assert.equal(fixture.last("revoke"), undefined);
  assert.equal(view.action("Confirm revoke Voltage A"), undefined);
  // Refresh accounts clears an armed revoke confirmation.
  await act(() => view.action("Revoke Voltage A").props.onPress());
  assert.ok(view.action("Confirm revoke Voltage A"));
  await act(() => view.action("Refresh accounts").props.onPress());
  await fixture.answer("list", store([readyClaude, pendingGemini]));
  assert.equal(view.action("Confirm revoke Voltage A"), undefined);
  // Hide collapses a card even if confirmRevoke was holding it open after a status transition.
  await act(() => view.action("Revoke Voltage G").props.onPress());
  assert.ok(view.action("Confirm revoke Voltage G"));
  await act(() => view.action("Refresh accounts").props.onPress());
  await fixture.answer("list", store([readyClaude, { ...pendingGemini, status: "ready" }]));
  assert.equal(view.action("Confirm revoke Voltage G"), undefined);
  assert.ok(view.action("Manage Voltage G"));
  // Confirming revoke sends the RPC and notifies routing.
  await act(() => view.action("Revoke Voltage A").props.onPress());
  await act(() => view.action("Confirm revoke Voltage A").props.onPress());
  assert.deepEqual(fixture.last("revoke").input, { targetRevision: "r", revision: "4", account: readyClaude.id });
  await fixture.answer("revoke", store([{ ...readyClaude, status: "revoked" }, pendingGemini], { revision: "5" }));
  assert.equal(changed, 1);
  await view.unmount();
});
