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

test("connect sends only provider, name and revision, starts inline sign-in, and revoke names the immutable ID", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "t", disabled: false });
  await fixture.answer("list", store([]));
  assert.match(view.text(), /No accounts yet/);
  await act(() => view.field("Provider").props.onValueChange("codex"));
  await act(() => view.field("Account name").props.onChangeText("Voltage A"));
  await act(() => view.action("Add account").props.onPress());
  assert.deepEqual(fixture.last("connect").input, { targetRevision: "t", revision: "4", provider: "codex", alias: "Voltage A" });
  await fixture.answer("connect", store([account("a", { alias: "Voltage A" })], { revision: "5" }));
  assert.deepEqual(fixture.last("setup.provider.connect").input, { targetRevision: "t", account: id("a"), provider: "codex" });
  await fixture.answer("setup.provider.connect", { account: id("a"), attempt: "pod-uid-1", state: "starting", needs_code: false });
  assert.match(view.text(), /Codex · Voltage A \(Signing in\)/);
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
  assert.match(view.text(), /1\. Claude Code · Voltage B \(Ready\)[\s\S]*2\. Codex · Voltage A/);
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

test("ChatGPT (codex) signs in inline via device link and copyable user_code with zero paste and auto-polls to ready", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  const copied = [];
  globalThis.__copied = async (text) => { copied.push(text); };
  opened.length = 0;
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
    await fixture.answer("list", store([]));
    await act(() => view.field("Provider").props.onValueChange("codex"));
    await act(() => view.action("Add account").props.onPress());
    const added = account("a", { provider: "codex", alias: "Codex" });
    await fixture.answer("connect", store([added], { revision: "5" }));
    assert.deepEqual(fixture.last("setup.provider.connect").input, { targetRevision: "r", account: id("a"), provider: "codex" });
    await fixture.answer("setup.provider.connect", { account: id("a"), attempt: "pod-codex-1", state: "starting", needs_code: false });
    await tick();
    await fixture.answer("setup.provider.connect-status", {
      account: id("a"), attempt: "pod-codex-1", state: "waiting_for_browser",
      url: "https://auth.openai.com/codex/device", user_code: "ABCD-12345", needs_code: false,
    });
    assert.match(view.text(), /Device code: ABCD-12345/);
    assert.equal(view.field("Paste code"), undefined, "Codex device auth needs zero paste");
    await act(() => view.action("Copy code").props.onPress());
    assert.deepEqual(copied, ["ABCD-12345"]);
    await act(() => view.action("Open Codex sign-in").props.onPress());
    assert.deepEqual(opened, ["https://auth.openai.com/codex/device"]);
    await tick();
    await fixture.answer("setup.provider.connect-status", {
      account: id("a"), attempt: "pod-codex-1", state: "ready", needs_code: false, subscription_type: "plus",
    });
    await fixture.answer("list", store([{ ...added, alias: "ada@example.com", status: "ready" }], { revision: "6" }));
    assert.match(view.text(), /Codex · ada@example\.com \(Ready\)/);
    assert.ok(view.action("Reconnect ada@example.com"));
    assert.equal(view.action("Use ada@example.com in Paseo"), undefined);
    assert.equal(view.action("Use ada@example.com for workers"), undefined);
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("Gemini signs in inline via Google authorize link and 1 code field (no terminal enroll dead-end)", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  opened.length = 0;
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([]));
    await act(() => view.field("Provider").props.onValueChange("gemini"));
    await act(() => view.action("Add account").props.onPress());
    const added = account("g", { provider: "gemini", alias: "Gemini" });
    await fixture.answer("connect", store([added], { revision: "5" }));
    assert.deepEqual(fixture.last("setup.provider.connect").input, { targetRevision: "r", account: id("g"), provider: "gemini" });
    await fixture.answer("setup.provider.connect", { account: id("g"), attempt: "pod-gem-1", state: "starting", needs_code: false });
    assert.equal(view.action("Copy enroll command"), undefined, "old terminal enroll command must be gone");
    await tick();
    const googleUrl = "https://accounts.google.com/o/oauth2/v2/auth?client_id=test&scope=email";
    await fixture.answer("setup.provider.connect-status", {
      account: id("g"), attempt: "pod-gem-1", state: "waiting_for_code", url: googleUrl, needs_code: true,
    });
    await act(() => view.action("Open Gemini sign-in").props.onPress());
    assert.deepEqual(opened, [googleUrl]);
    const code = "4/0AexampleGoogleCode_123";
    await act(() => view.field("Paste code").props.onChangeText(code));
    await act(() => view.action("Submit code").props.onPress());
    assert.deepEqual(fixture.last("setup.provider.connect-code").input, {
      targetRevision: "r", account: id("g"), provider: "gemini", attempt: "pod-gem-1", code,
    });
    await fixture.answer("setup.provider.connect-code", { account: id("g"), attempt: "pod-gem-1", state: "verifying", needs_code: false });
    await tick();
    await fixture.answer("setup.provider.connect-status", { account: id("g"), attempt: "pod-gem-1", state: "ready", needs_code: false });
    await fixture.answer("list", store([{ ...added, alias: "ada@voltage.cloud", status: "ready" }], { revision: "6" }));
    assert.match(view.text(), /Gemini · ada@voltage\.cloud \(Ready\)/);
    assert.ok(view.action("Reconnect ada@voltage.cloud"));
    await view.unmount();
  } finally { opened.length = 0; mock.timers.reset(); }
});

test("Grok signs in inline via xAI device link and copyable user_code with Grok-specific hint", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  opened.length = 0;
  try {
    const fixture = rpc();
    const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false });
    await fixture.answer("list", store([]));
    await act(() => view.field("Provider").props.onValueChange("grok"));
    await act(() => view.action("Add account").props.onPress());
    const added = account("x", { provider: "grok", alias: "Grok" });
    await fixture.answer("connect", store([added], { revision: "5" }));
    assert.deepEqual(fixture.last("setup.provider.connect").input, { targetRevision: "r", account: id("x"), provider: "grok" });
    await fixture.answer("setup.provider.connect", { account: id("x"), attempt: "pod-grok-1", state: "starting", needs_code: false });
    await tick();
    const grokUrl = "https://accounts.x.ai/oauth2/device?user_code=WQZ8-GWWQ";
    await fixture.answer("setup.provider.connect-status", {
      account: id("x"), attempt: "pod-grok-1", state: "waiting_for_browser", url: grokUrl, user_code: "WQZ8-GWWQ", needs_code: false,
    });
    assert.match(view.text(), /Device code: WQZ8-GWWQ/);
    assert.match(view.text(), /Open the Grok sign-in page below and enter this code/);
    assert.doesNotMatch(view.text(), /Open the ChatGPT sign-in page below/);
    await act(() => view.action("Open Grok sign-in").props.onPress());
    assert.deepEqual(opened, [grokUrl]);
    await tick();
    await fixture.answer("setup.provider.connect-status", { account: id("x"), attempt: "pod-grok-1", state: "ready", needs_code: false });
    await fixture.answer("list", store([{ ...added, alias: "dev@voltage.cloud", status: "ready" }], { revision: "6" }));
    assert.match(view.text(), /Grok · dev@voltage\.cloud \(Ready\)/);
    assert.ok(view.action("Reconnect dev@voltage.cloud"));
    await view.unmount();
  } finally { opened.length = 0; mock.timers.reset(); }
});

test("Claude shows token_expires_at and Renew (also for legacy volume accounts), live statuses, Rename, and Discard", async () => {
  const fixture = rpc();
  const futureReset = Math.floor(Date.now() / 1000) + 3600;
  const expiry = Date.UTC(2027, 5, 15) / 1000;
  const claudeExpiring = account("a", { provider: "claude", alias: "Claude Main", status: "ready", token: true, token_expires_at: expiry });
  const claudeLegacy = account("b", { provider: "claude", alias: "Claude Legacy", status: "ready" });
  const codexExhausted = account("c", { provider: "codex", alias: "Codex Busy", status: "ready", exhausted_until: futureReset });
  const geminiNeedsSignin = account("d", { provider: "gemini", alias: "Gemini Stale", status: "ready", needs_signin: true });
  const pendingStale = account("e", { provider: "claude", alias: "Unused Draft", status: "pending" });
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await fixture.answer("list", store([claudeExpiring, claudeLegacy, codexExhausted, geminiNeedsSignin, pendingStale]));
  const text = view.text();
  assert.match(text, /Claude Code · Claude Main \(Ready\) · Sign-in ends 2027-06-15/);
  assert.match(text, /Codex · Codex Busy \(Exhausted until /);
  assert.match(text, /Gemini · Gemini Stale \(Needs sign-in\)/);
  assert.match(text, /Claude Code · Unused Draft \(Needs sign-in\)/);
  await act(() => view.action("Manage Claude Main").props.onPress());
  assert.ok(view.action("Renew Claude Main"));
  await act(() => view.action("Manage Claude Legacy").props.onPress());
  assert.ok(view.action("Renew Claude Legacy"));
  await act(() => view.field("Rename Claude Main").props.onChangeText("Work Primary"));
  await act(() => view.action("Save name for Claude Main").props.onPress());
  assert.deepEqual(fixture.last("rename").input, { targetRevision: "r", revision: "4", account: id("a"), alias: "Work Primary" });
  await fixture.answer("rename", store([{ ...claudeExpiring, alias: "Work Primary" }, claudeLegacy, codexExhausted, geminiNeedsSignin, pendingStale], { revision: "5" }));
  assert.match(view.text(), /Renamed to Work Primary/);
  assert.ok(view.action("Discard Unused Draft"));
  assert.equal(view.action("Discard Work Primary"), undefined, "ready accounts cannot be discarded");
  await act(() => view.action("Discard Unused Draft").props.onPress());
  assert.deepEqual(fixture.last("discard").input, { targetRevision: "r", revision: "5", account: id("e") });
  await fixture.answer("discard", store([{ ...claudeExpiring, alias: "Work Primary" }, claudeLegacy, codexExhausted, geminiNeedsSignin], { revision: "6" }));
  assert.match(view.text(), /Unused Draft was discarded/);
  assert.doesNotMatch(view.text(), /Use .* in Paseo|Use .* for workers|claude setup-token|workspace access token/);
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
    assert.match(view.text(), /Claude Code · dev@example\.com \(Ready\)/);
    assert.ok(view.action("Renew dev@example.com"));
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
    await act(() => view.action("Renew Voltage C").props.onPress());
    await fixture.answer("setup.provider.renew", { account: id("c"), attempt: "pod-uid-1", state: "verifying", needs_code: false });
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
    await act(() => view.action("Renew Voltage C").props.onPress());
    await fixture.answer("setup.provider.renew", { account: id("c"), attempt: "pod-uid-1", state: "verifying", needs_code: false });
    await tick();
    const poll = fixture.last("setup.provider.connect-status");
    await act(() => view.action("Cancel sign-in").props.onPress());
    // The poll finalized the runner; its reply belongs to the cancelled generation.
    poll.resolve({ account: id("c"), attempt: "pod-uid-1", state: "ready", needs_code: false, subscription_type: "max" });
    await flush();
    // The manager finds the attempt gone and reports the stored account.
    await fixture.answer("setup.provider.connect-cancel", { account: id("c"), state: "ready" });
    await fixture.answer("list", store([account("c", { provider: "claude", status: "ready", alias: "new@example.invalid" })]));
    assert.match(view.text(), /Claude Code · new@example\.invalid \(Ready\)/);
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
    // Renew, then the poll finishes the attempt as failed while Cancel waits.
    await act(() => view.action("Renew Voltage C").props.onPress());
    await fixture.answer("setup.provider.renew", { account: id("c"), attempt: "pod-uid-1", state: "verifying", needs_code: false });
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
    assert.ok(view.action("Renew Voltage C"));
    // A cancel that itself finished an attempt with an error shows it.
    await act(() => view.action("Renew Voltage C").props.onPress());
    await fixture.answer("setup.provider.renew", { account: id("c"), attempt: "pod-uid-2", state: "verifying", needs_code: false });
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

test("hosted routing distinguishes missing subscriptions, shared agents and explicit overrides", async () => {
  for (const [reason, explanation] of [
    ["no_connected_account", /Eligible for automatic routing.*recommend connecting.*remote hosted instance.*Accounts.*Add account.*sign-in/],
    ["shared", /Ineligible for automatic routing.*delegate between your own shared agents/],
    ["worker_off", /You set this agent to its developer profile/],
  ]) {
    const fixture = rpc();
    const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
    await fixture.answer("list", store([]));
    await fixture.answer("routing", preview([row({ uses: "developer", accounts: [], provider: undefined,
      setting: reason === "worker_off" ? "off" : "default", reason })]));
    assert.match(view.text(), /Scout: developer profile/);
    assert.match(view.text(), explanation);
    if (reason !== "no_connected_account") assert.doesNotMatch(view.text(), /Add account|Recommended:/);
    await view.unmount();
  }
});

test("automatic routing shows the default, what each agent uses, and why", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([
    row(),
    row({ agent: HELPER, name: "Helper", revision: "3", uses: "developer", provider: undefined, accounts: [], reason: "cleared_list", review: true }),
    row({ agent: SHARED, name: "Greeter", revision: "4", setting: "custom", uses: "custom", provider: undefined, accounts: [id("c")] }),
    row({ agent: "d4".repeat(32), name: "Brokkr", revision: "5", provider: undefined }),
  ]));
  assert.equal(view.action("Save default"), undefined);
  const text = view.text();
  assert.match(text, /Scout: all ready Claude Code accounts: 2/);
  // A cross-provider row from a newer manager names no provider.
  assert.match(text, /Brokkr: your ready accounts, any provider: 2/);
  assert.match(text, /Helper: developer profile \(review\)/);
  assert.match(text, /earlier Ghost Kitchen Setup cleared this agent's custom list/);
  assert.match(text, /Greeter: custom order: Voltage C/);
  await act(() => view.action("Edit routing").props.onPress());
  await act(() => view.action("Edit Scout").props.onPress());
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
  await act(() => view.action("Edit Scout").props.onPress());
  await act(() => view.field("Default for agents without their own setting").props.onValueChange("off"));
  await act(() => view.action("Save default").props.onPress());
  assert.deepEqual(fixture.last("set-default").input, { targetRevision: "t", revision: "", default: "off" });
  await fixture.answer("set-default", { default: "off", default_revision: "5" });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([row({ uses: "developer", accounts: [], provider: undefined, reason: "owner_off" })], { default: "off", default_revision: "5" }));
  assert.match(view.text(), /Default saved: Developer profile/);
  assert.match(view.text(), /Your default is the developer profile/);
  // The developer profile is explained and a routed account is recommended
  // without changing the saved assignment.
  assert.match(view.text(), /Recommended: /);
  assert.match(view.text(), /Nothing changes until you apply it|remote hosted instance/);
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
  await act(() => view.action("Edit Scout").props.onPress());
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
  assert.match(view4.text(), /Could not read automatic routing/);
  assert.doesNotMatch(view4.text(), /Temporary read failure/);
  await act(() => view4.action("Refresh routing").props.onPress());
  await recovery.answer("list", { enabled: false, revision: "", accounts: [] });
  await recovery.answer("routing", preview([row({ reason: "routing_disabled" })]));
  assert.doesNotMatch(view4.text(), /Temporary read failure/);
  assert.match(view4.text(), /Work account routing is off on this Sandbox manager/);
  assert.match(view4.text(), /launches stop/);
  await act(() => view4.action("Edit routing").props.onPress());
  await act(() => view4.action("Edit Scout").props.onPress());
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

test("account load can recover and a second Claude subscription keeps its own sign-in", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "t", disabled: false });
  await fixture.refuse("list", "Register an agent from Ghost Kitchen Setup on your personal host first, so the manager can confirm this daemon's delegation.");
  assert.match(view.text(), /Could not read accounts. Refresh accounts/);
  assert.doesNotMatch(view.text(), /Register an agent|No subscriptions ready/);
  await act(() => view.action("Refresh accounts").props.onPress());
  const first = account("a", { provider: "claude", status: "ready" });
  await fixture.answer("list", store([first]));
  assert.doesNotMatch(view.text(), /Register an agent/);
  assert.match(view.text(), /Ready · Voltage A/);
  await act(() => view.action("Add account").props.onPress());
  const second = account("b", { provider: "claude" });
  await fixture.answer("connect", store([first, second], { revision: "5" }));
  assert.equal(fixture.last("setup.provider.connect").input.account, second.id);
  await fixture.refuse("setup.provider.connect", "Unavailable");
  assert.ok(view.action("Sign in Voltage B"));
  await act(() => view.action("Manage Voltage A").props.onPress());
  assert.ok(view.action("Renew Voltage A"));
  assert.equal(view.actions("Add account").length, 1);
  assert.match(view.text(), /Select Sign in to retry/);
  await act(() => view.action("Refresh accounts").props.onPress());
  const subscriptions = [first, { ...second, status: "ready" }];
  await fixture.answer("list", store(subscriptions, { revision: "6" }));
  assert.match(view.text(), /Ready · Voltage A, Voltage B/);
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
  assert.match(view.text(), /Saved order · Claude Code · Voltage A \(Ready\)/);
  await act(() => view.rendered.update(React.createElement(WorkerAccountList, {
    ...props, snapshot: store([{ ...a, status: "revoked" }, b]),
  })));
  assert.match(view.text(), /Saved order · Claude Code · Voltage A \(Revoked\)/);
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
  await act(() => view.action("Edit Scout").props.onPress());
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

test("ready accounts collapse behind Manage while pending accounts stay open, and revoke requires confirmation", async () => {
  const fixture = rpc();
  let changed = 0;
  const readyClaude = account("a", { provider: "claude", status: "ready", token: true });
  const pendingGemini = account("g", { provider: "gemini", status: "pending" });
  const view = await mount(HostedWorkAccounts, {
    targetRevision: "r", disabled: false, onAccountsChanged: () => { changed++; },
  });
  await fixture.answer("list", store([readyClaude, pendingGemini]));
  assert.ok(view.action("Manage Voltage A"));
  assert.match(view.text(), /Claude Code · Voltage A \(Ready\)/);
  assert.equal(view.action("Renew Voltage A"), undefined);
  assert.equal(view.action("Revoke Voltage A"), undefined);
  assert.ok(view.action("Sign in Voltage G"));
  assert.equal(view.action("Copy enroll command"), undefined);
  await act(() => view.action("Manage Voltage A").props.onPress());
  assert.ok(view.action("Hide Voltage A"));
  await act(() => view.action("Revoke Voltage A").props.onPress());
  assert.equal(fixture.last("revoke"), undefined);
  assert.match(view.text(), /Running sessions end immediately/);
  await act(() => view.action("Cancel revoke").props.onPress());
  assert.equal(fixture.last("revoke"), undefined);
  assert.equal(view.action("Confirm revoke Voltage A"), undefined);
  await act(() => view.action("Revoke Voltage A").props.onPress());
  assert.ok(view.action("Confirm revoke Voltage A"));
  await act(() => view.action("Refresh accounts").props.onPress());
  await fixture.answer("list", store([readyClaude, pendingGemini]));
  assert.equal(view.action("Confirm revoke Voltage A"), undefined);
  await act(() => view.action("Revoke Voltage G").props.onPress());
  assert.ok(view.action("Confirm revoke Voltage G"));
  await act(() => view.action("Refresh accounts").props.onPress());
  await fixture.answer("list", store([readyClaude, { ...pendingGemini, status: "ready" }]));
  assert.equal(view.action("Confirm revoke Voltage G"), undefined);
  assert.ok(view.action("Manage Voltage G"));
  await act(() => view.action("Revoke Voltage A").props.onPress());
  await act(() => view.action("Confirm revoke Voltage A").props.onPress());
  assert.deepEqual(fixture.last("revoke").input, { targetRevision: "r", revision: "4", account: readyClaude.id });
  await fixture.answer("revoke", store([{ ...readyClaude, status: "revoked" }, pendingGemini], { revision: "5" }));
  assert.equal(changed, 1);
  await view.unmount();
});

test("Routing & personas exposes pool order, model/effort defaults, persona levels, and pinning", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  const initialStore = store([
    account("a", { provider: "claude", alias: "Claude A", status: "ready" }),
    account("b", { provider: "codex", alias: "Codex B", status: "ready" }),
  ]);
  await fixture.answer("list", initialStore);
  await fixture.answer("routing", preview([row({ level: "standard" })]));

  // An independent account priority save must not discard a hidden model draft.
  await act(() => view.action("Edit model defaults").props.onPress());
  await act(() => view.field("Edit level").props.onValueChange("deep"));
  await act(() => view.field("Deep · Claude Code model").props.onChangeText("claude-opus-4-7"));
  await act(() => view.action("Hide model defaults").props.onPress());
  // 1. Pool order (gateway-allowed `pool`).
  await act(() => view.action("Edit pool order").props.onPress());
  await act(() => view.field("Add account to pool order").props.onValueChange(id("a")));
  await act(() => view.field("Add account to pool order").props.onValueChange(id("b")));
  await act(() => view.action("Save pool order").props.onPress());
  assert.deepEqual(fixture.last("pool").input, { targetRevision: "t", revision: "4", tiers: [[id("a")], [id("b")]] });
  const pooledStore = { ...initialStore, revision: "5", pool: { tiers: [[id("a")], [id("b")]] } };
  await fixture.answer("pool", pooledStore);
  assert.match(view.text(), /Pool order saved/);

  // 2. Model & effort defaults (`set-model-policy`).
  await act(() => view.action("Edit model defaults").props.onPress());
  assert.equal(view.field("Deep · Claude Code model").props.initialValue, "claude-opus-4-7");
  assert.equal(view.field("Standard · Claude Code model"), undefined);
  await act(() => view.field("Deep · Claude Code effort").props.onValueChange("xhigh"));
  await act(() => view.action("Save model defaults").props.onPress());
  const policyCall = fixture.last("set-model-policy");
  assert.equal(policyCall.input.revision, "5");
  assert.equal(policyCall.input.policy.levels.deep.claude.model, "claude-opus-4-7");
  assert.equal(policyCall.input.policy.levels.deep.claude.effort, "xhigh");
  await fixture.answer("set-model-policy", { ...pooledStore, revision: "6", model_policy: policyCall.input.policy });
  assert.match(view.text(), /Model defaults saved/);

  // 3. Persona level (`set-level`) and pinning to provider.
  await act(() => view.action("Edit routing").props.onPress());
  await act(() => view.action("Edit Scout").props.onPress());
  await act(() => view.field("Level for Scout").props.onValueChange("deep"));
  await act(() => view.action("Save level for Scout").props.onPress());
  assert.deepEqual(fixture.last("set-level").input, { targetRevision: "t", agent: AGENT, revision: "9", level: "deep" });
  await fixture.answer("set-level", { ...worker([]), level: "deep" });
  await fixture.answer("list", { ...pooledStore, revision: "6", model_policy: policyCall.input.policy });
  await fixture.answer("routing", preview([row({ level: "deep", revision: "10" })]));
  assert.match(view.text(), /Scout: Deep level saved/);

  await act(() => view.field("Pin Scout to an account or provider").props.onValueChange("provider:codex"));
  await act(() => view.action("Pin Scout").props.onPress());
  assert.deepEqual(fixture.last("assign").input, {
    targetRevision: "t", agent: AGENT, revision: "10", routes: [{ select: { provider: "codex" } }],
  });
  await fixture.answer("assign", worker([{ select: { provider: "codex" } }]));
  await fixture.answer("list", { ...pooledStore, revision: "6", model_policy: policyCall.input.policy });
  await fixture.answer("routing", preview([row({ setting: "custom", uses: "custom", accounts: [], level: "deep", revision: "11" })]));
  assert.match(view.text(), /Scout pinned/);
  await view.unmount();
});

const credsOutput = join(root, "creds.cjs");
await build({
  entryPoints: [fileURLToPath(new URL("./client/hosted-credentials.tsx", import.meta.url))],
  outfile: credsOutput, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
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
const { HostedCredentials } = load(credsOutput);

test("Hosted Credentials & identity shows presence and delegation status and updates write-only daemon credentials", async () => {
  const fixture = rpc();
  const view = await mount(HostedCredentials, { targetRevision: "t", disabled: false });
  const baseProfile = {
    stored: true, gateway_pubkey: "1".repeat(64), github_login: "ada-l", git_name: "Ada", git_email: "ada@example.invalid",
    github_token: true, git_signing_key: true, via_profile: true, op_token: true, codex_login: false, models: [],
    paseo_github_read_token: false, paseo_via_profile: false, paseo_op_token: false,
  };
  await fixture.answer("setup.credentials.status", {
    profile: baseProfile,
    delegation: { active: true, permissions: ["channel-members"], expires_at: Date.UTC(2027, 2, 1) / 1000 },
  });
  assert.match(view.text(), /Owner delegation: active until 2027-03-01/);
  assert.match(view.text(), /Enrolled GitHub account: ada-l/);
  assert.match(view.text(), /Daemon GitHub read token: Not set/);
  assert.match(view.text(), /Daemon Via credentials: Not set/);

  await act(() => view.action("Check again").props.onPress());
  await fixture.answer("setup.credentials.status", {
    profile: baseProfile,
    delegation: { active: false, permissions: [], expires_at: null },
  });
  assert.match(view.text(), /Owner delegation: inactive or expired/);

  await act(() => view.action("Update daemon credentials").props.onPress());
  assert.equal(view.action("Save GitHub read token").props.disabled, true);
  await act(() => view.field("Daemon GitHub read token").props.onChangeText("github_pat_fixtureSecret123"));
  assert.equal(view.action("Save GitHub read token").props.disabled, false);
  await act(() => view.action("Save GitHub read token").props.onPress());
  assert.deepEqual(fixture.last("setup.credentials.set").input, {
    targetRevision: "t", github_read_token: "github_pat_fixtureSecret123",
  });
  await fixture.answer("setup.credentials.set", {
    credential_presence: { github_read_token: true, via_profile: false, op_token: false },
  });
  assert.match(view.text(), /Daemon GitHub read token: Configured/);
  assert.doesNotMatch(view.text(), /github_pat_fixtureSecret123/, "secret never shown on screen");

  await act(() => view.input("Daemon Via TOML configuration").props.onChangeText("[providers]\n"));
  assert.equal(view.action("Save Via credentials").props.disabled, true, "requires both via fields");
  await act(() => view.field("Daemon Via vault token").props.onChangeText("ops_fixtureDaemonToken"));
  await act(() => view.action("Save Via credentials").props.onPress());
  assert.deepEqual(fixture.last("setup.credentials.set").input, {
    targetRevision: "t", via_profile: "[providers]\n", op_token: "ops_fixtureDaemonToken",
  });
  await fixture.answer("setup.credentials.set", {
    credential_presence: { github_read_token: true, via_profile: true, op_token: true },
  });
  assert.match(view.text(), /Daemon Via credentials: Configured/);
  assert.doesNotMatch(view.text(), /ops_fixtureDaemonToken/, "secret never shown on screen");

  await act(() => view.action("Clear GitHub read token").props.onPress());
  assert.deepEqual(fixture.last("setup.credentials.set").input, { targetRevision: "t", github_read_token: null });
  await fixture.answer("setup.credentials.set", {
    credential_presence: { github_read_token: false, via_profile: true, op_token: true },
  });
  assert.match(view.text(), /Daemon GitHub read token: Not set/);

  await act(() => view.action("Clear Via credentials").props.onPress());
  assert.deepEqual(fixture.last("setup.credentials.set").input, { targetRevision: "t", via_profile: null, op_token: null });
  await fixture.answer("setup.credentials.set", {
    credential_presence: { github_read_token: false, via_profile: false, op_token: false },
  });
  assert.match(view.text(), /Daemon Via credentials: Not set/);

  // Regression: gitKey and viaKey are independent — saving GitHub read token must not remount Via inputs blank.
  await act(() => view.input("Daemon Via TOML configuration").props.onChangeText("[providers]\n[services]\n"));
  await act(() => view.field("Daemon Via vault token").props.onChangeText("ops_keepMeVisible"));
  await act(() => view.field("Daemon GitHub read token").props.onChangeText("github_pat_onlyGitClears"));
  const viaNodeBefore = view.input("Daemon Via TOML configuration");
  const opNodeBefore = view.field("Daemon Via vault token");
  await act(() => view.action("Save GitHub read token").props.onPress());
  await fixture.answer("setup.credentials.set", {
    credential_presence: { github_read_token: true, via_profile: false, op_token: false },
  });
  assert.equal(view.input("Daemon Via TOML configuration"), viaNodeBefore, "Via TOML input must not remount on GitHub save");
  assert.equal(view.field("Daemon Via vault token"), opNodeBefore, "Via vault token input must not remount on GitHub save");
  assert.equal(view.input("Daemon Via TOML configuration").props.value, "[providers]\n[services]\n");
  assert.equal(view.action("Save Via credentials").props.disabled, false);

  // And saving Via credentials must not remount an in-progress GitHub token input.
  await act(() => view.field("Daemon GitHub read token").props.onChangeText("github_pat_keepMeWhileViaSaves"));
  const gitNodeBefore = view.field("Daemon GitHub read token");
  await act(() => view.action("Save Via credentials").props.onPress());
  await fixture.answer("setup.credentials.set", {
    credential_presence: { github_read_token: true, via_profile: true, op_token: true },
  });
  assert.equal(view.field("Daemon GitHub read token"), gitNodeBefore, "GitHub input must not remount on Via save");
  assert.equal(view.action("Save GitHub read token").props.disabled, false);
  await view.unmount();
});

test("ModelPolicyEditor preserves custom CLI levels, custom default_level, and omitted effort/model fields", async () => {
  const fixture = rpc();
  const customPolicy = {
    version: 1,
    default_level: "fast",
    levels: {
      fast: { claude: { model: "claude-haiku-4-5" } },
      standard: { claude: { model: "claude-sonnet-4-6" } },
    },
  };
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  const initialStore = store([account("a", { provider: "claude", alias: "Claude A", status: "ready" })], {
    model_policy: customPolicy,
  });
  await fixture.answer("list", initialStore);
  await fixture.answer("routing", preview([row()]));

  await act(() => view.action("Edit model defaults").props.onPress());
  assert.match(view.text(), /Preserving additional custom levels: fast/);
  assert.match(view.text(), /fast \(inherited\)/);
  assert.equal(view.field("Standard · Claude Code effort").props.value, "", "omitted effort stays Provider default");
  assert.equal(view.field("Standard · Codex model").props.initialValue, "", "omitted model is not backfilled");
  assert.equal(view.action("Save model defaults").props.disabled, true, "no unsaved changes yet");

  await act(() => view.field("Edit level").props.onValueChange("deep"));
  await act(() => view.field("Deep · Claude Code model").props.onChangeText("claude-opus-4-6"));
  assert.equal(view.action("Save model defaults").props.disabled, false);
  await act(() => view.action("Save model defaults").props.onPress());
  const sent = fixture.last("set-model-policy").input.policy;
  assert.equal(sent.default_level, "fast");
  assert.deepEqual(sent.levels.fast, { claude: { model: "claude-haiku-4-5" } });
  assert.deepEqual(sent.levels.standard, { claude: { model: "claude-sonnet-4-6" } });
  assert.deepEqual(sent.levels.deep, { claude: { model: "claude-opus-4-6" } });
  await fixture.answer("set-model-policy", { ...initialStore, revision: "5", model_policy: sent });
  assert.match(view.text(), /Model defaults saved/);
  await view.unmount();
});

test("ModelPolicyEditor offers listed models and their efforts, keeps unlisted saved values, and falls back to text", async () => {
  const fixture = rpc();
  const stalePolicy = {
    version: 1,
    default_level: "standard",
    levels: {
      standard: { codex: { model: "gpt-5.4", effort: "medium" }, gemini: { model: "gemini-2.5-pro" } },
      deep: { claude: { model: "claude-opus-5-5", effort: "max" } },
    },
  };
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  const initialStore = store([account("a", { provider: "codex", alias: "Codex A", status: "ready" })], { model_policy: stalePolicy });
  await fixture.answer("list", initialStore);
  await fixture.answer("routing", preview([row()]));
  await act(() => view.action("Edit model defaults").props.onPress());
  assert.equal(view.field("Standard · Codex model").type, "SettingsInput", "free text until the listing arrives");
  assert.deepEqual(fixture.last("provider-models").input, { targetRevision: "t" });
  await fixture.answer("provider-models", {
    codex: [
      { id: "gpt-6.3-astra", description: "Our most capable and intuitive model.", efforts: ["low", "medium", "high", "xhigh"], default_effort: "medium" },
      { id: "gpt-6-luna", efforts: [] },
    ],
    claude: [{ id: "claude-opus-5-5", description: "Most capable.", efforts: ["low", "high"] }],
    gemini: null,
    grok: null,
  });

  const codex = view.field("Standard · Codex model");
  assert.equal(codex.type, "SettingsSelect");
  assert.equal(codex.props.value, "gpt-5.4");
  assert.deepEqual(codex.props.options, [
    { value: "", label: "Provider default" },
    { value: "gpt-5.4", label: "gpt-5.4 (not offered by this Codex)" },
    { value: "gpt-6.3-astra", label: "gpt-6.3-astra · Our most capable and intuitive model." },
    { value: "gpt-6-luna", label: "gpt-6-luna" },
  ]);
  // An unknown model's efforts are the fixed set.
  assert.deepEqual(view.field("Standard · Codex effort").props.options.map(o => o.value), ["", "low", "medium", "high", "xhigh"]);
  // Gemini has no listing: free text with a hint.
  const gemini = view.field("Standard · Gemini model");
  assert.equal(gemini.type, "SettingsInput");
  assert.equal(gemini.props.initialValue, "gemini-2.5-pro");
  assert.match(gemini.props.hint, /cannot list Gemini models/);
  // A saved effort the model does not offer stays visible.
  await act(() => view.field("Edit level").props.onValueChange("deep"));
  assert.deepEqual(view.field("Deep · Claude Code effort").props.options, [
    { value: "", label: "Provider default" },
    { value: "max", label: "max (not offered by this model)" },
    { value: "low", label: "low" },
    { value: "high", label: "high" },
  ]);

  await act(() => view.field("Edit level").props.onValueChange("standard"));
  await act(() => view.field("Standard · Codex model").props.onValueChange("gpt-6.3-astra"));
  assert.deepEqual(view.field("Standard · Codex effort").props.options.map(o => o.label),
    ["Provider default", "low", "medium (model default)", "high", "xhigh"]);
  // A listed model without reported efforts keeps the fixed set.
  await act(() => view.field("Edit level").props.onValueChange("deep"));
  await act(() => view.field("Deep · Codex model").props.onValueChange("gpt-6-luna"));
  assert.deepEqual(view.field("Deep · Codex effort").props.options.map(o => o.value), ["", "low", "medium", "high", "xhigh"]);
  await act(() => view.field("Deep · Claude Code effort").props.onValueChange("high"));
  await act(() => view.action("Save model defaults").props.onPress());
  const sent = fixture.last("set-model-policy").input.policy;
  assert.deepEqual(sent.levels.standard, { codex: { model: "gpt-6.3-astra", effort: "medium" }, gemini: { model: "gemini-2.5-pro" } });
  assert.deepEqual(sent.levels.deep, { claude: { model: "claude-opus-5-5", effort: "high" }, codex: { model: "gpt-6-luna" } });
  await view.unmount();
});

test("ModelPolicyEditor keeps free-text models when the listing fails", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  await fixture.answer("list", store([account("a", { provider: "codex", alias: "Codex A", status: "ready" })]));
  await fixture.answer("routing", preview([row()]));
  await act(() => view.action("Edit model defaults").props.onPress());
  await fixture.refuse("provider-models", "unavailable");
  assert.equal(view.field("Standard · Codex model").type, "SettingsInput");
  assert.equal(view.field("Standard · Codex model").props.hint, undefined);
  assert.doesNotMatch(view.text(), /unavailable/);
  await view.unmount();
});

test("Renew clears stale needs_signin liveMarks immediately and refreshes roster marks", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const fixture = rpc();
    const claude = account("c", { provider: "claude", alias: "Claude Main", status: "ready" });
    let setMarksOuter;
    function Harness() {
      const [marks, setMarks] = React.useState({});
      const [rev, setRev] = React.useState(0);
      setMarksOuter = setMarks;
      return React.createElement(HostedWorkAccounts, {
        targetRevision: "r", disabled: false, hosted: true, liveMarks: marks,
        onAccountsChanged: () => setRev(v => v + 1),
      }, storeSnap => React.createElement(HostedAgentAccounts, {
        targetRevision: "r", disabled: false, snapshot: storeSnap, refreshRevision: rev, onMarks: setMarks,
      }));
    }
    const view = await mount(Harness, {});
    await fixture.answer("list", store([claude]));
    await fixture.answer("roster", {
      ...store([{ ...claude, needs_signin: true }]),
      workers: [{ agent: AGENT, name: "Scout", accounts: [claude.id] }],
      workers_truncated: false, marks_unavailable: false,
    });
    assert.match(view.text(), /Claude Code · Claude Main \(Needs sign-in\)/);
    await act(() => view.action("Renew Claude Main").props.onPress());
    await fixture.answer("setup.provider.renew", { account: claude.id, attempt: "pod-renew-1", state: "verifying", needs_code: false });
    await tick();
    await fixture.answer("setup.provider.connect-status", { account: claude.id, attempt: "pod-renew-1", state: "ready", needs_code: false });
    // Even before the refreshed roster arrives, list refresh + clearedSigninMarks shows Ready (not stuck Needs sign-in).
    await fixture.answer("list", store([claude], { revision: "5" }));
    assert.match(view.text(), /Claude Code · Claude Main \(Ready\)/);
    // And HostedAgentAccounts re-reads roster with fresh marks.
    await fixture.answer("roster", {
      ...store([claude], { revision: "5" }),
      workers: [{ agent: AGENT, name: "Scout", accounts: [claude.id] }],
      workers_truncated: false, marks_unavailable: false,
    });
    assert.match(view.text(), /Claude Code · Claude Main \(Ready\)/);
    assert.ok(typeof setMarksOuter === "function");
    await view.unmount();
  } finally { mock.timers.reset(); }
});

test("with no ready subscription, the hosted view mentions Developer profile credentials without implying they work or fail", async () => {
  const fixture = rpc();
  const view = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await fixture.answer("list", store([]));
  assert.match(view.text(), /No subscriptions ready yet/);
  assert.match(view.text(), /Developer profile can use model credentials you enroll separately/);
  assert.match(view.text(), /not checked here, so this does not mean your agents are unusable/);
  assert.doesNotMatch(view.text(), /verified|are valid\b/);
  await view.unmount();
  const ready = rpc();
  const withReady = await mount(HostedWorkAccounts, { targetRevision: "r", disabled: false, hosted: true });
  await ready.answer("list", store([account("a", { status: "ready" })]));
  assert.doesNotMatch(withReady.text(), /Developer profile can use/);
  await withReady.unmount();
});

test("seven agents share one editor and saving a level preserves an independent routing draft", async () => {
  const fixture = rpc();
  const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false });
  const workers = Array.from({ length: 7 }, (_, i) =>
    row({ agent: String(i).repeat(64), name: i < 2 ? "Scout" : `Worker ${i}` }));
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview(workers));
  assert.match(view.text(), /agent or provider default \(inherited\)/);
  assert.ok(view.action("Edit Scout (00000000)"));
  await act(() => view.action("Edit Worker 6").props.onPress());
  await act(() => view.field("Level for Worker 6").props.onValueChange("deep"));
  await act(() => view.field("Routing for Worker 6").props.onValueChange("off"));
  await act(() => view.action("Edit Scout (11111111)").props.onPress());
  assert.equal(view.field("Level for Worker 6"), undefined);
  await act(() => view.action("Edit Worker 6").props.onPress());
  assert.equal(view.field("Level for Worker 6").props.value, "deep");
  await act(() => view.action("Save level for Worker 6").props.onPress());
  assert.equal(fixture.last("set-level").input.agent, workers[6].agent);
  await fixture.answer("set-level", { ...worker([]), level: "deep" });
  await fixture.answer("list", claudeStore());
  workers[6] = { ...workers[6], revision: "10", level: "deep" };
  await fixture.answer("routing", preview(workers));
  assert.equal(view.field("Routing for Worker 6").props.value, "off");
  assert.match(view.text(), /Deep \(override\)/);
  await view.unmount();
});

test("saving a level advances an open account order without replacing its draft", async () => {
  const fixture = rpc();
  const props = { targetRevision: "t", disabled: false, snapshot: claudeStore() };
  function Editors() {
    const [levelUpdate, setUpdate] = React.useState();
    return React.createElement(React.Fragment, null,
      React.createElement(AutomaticRouting, { ...props, onLevelSaved: (worker, previousRevision) =>
        setUpdate({ targetRevision: "t", worker, previousRevision }) }),
      React.createElement(WorkerAccountList, { ...props, agent: AGENT, name: "Scout", levelUpdate }));
  }
  const view = await mount(Editors, {});
  const routes = [{ provider: "claude", account: id("b") }];
  const base = row({ setting: "custom", uses: "custom", accounts: [id("b")] });
  await fixture.answer("show", worker(routes));
  await fixture.answer("routing", preview([base]));
  await act(() => view.field("Add to this list").props.onValueChange(id("c")));
  await act(() => view.action("Edit routing").props.onPress());
  await act(() => view.action("Edit Scout").props.onPress());
  await act(() => view.field("Level for Scout").props.onValueChange("deep"));
  await act(() => view.action("Save level for Scout").props.onPress());
  await fixture.answer("set-level", { ...worker(routes), revision: "10", level: "deep" });
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([{ ...base, revision: "10", level: "deep" }]));
  await act(() => view.action("Save account list").props.onPress());
  const sent = fixture.last("assign").input;
  assert.equal(sent.revision, "10");
  assert.deepEqual(sent.routes, [...routes, { provider: "claude", account: id("c") }]);
  await fixture.answer("assign", { ...worker(sent.routes), revision: "11", level: "deep" });
  assert.match(view.text(), /Account list saved/);
  await view.unmount();
});

for (const level of [true, false]) {
  test(`retry after saving ${level ? "level" : "mode"} retains the independent draft`, async () => {
    const fixture = rpc();
    const view = await mount(AutomaticRouting, { targetRevision: "t", disabled: false, snapshot: claudeStore() });
    await fixture.answer("routing", preview([row()]));
    await act(() => view.action("Edit routing").props.onPress());
    await act(() => view.action("Edit Scout").props.onPress());
    await act(() => view.field("Level for Scout").props.onValueChange("deep"));
    await act(() => view.field("Routing for Scout").props.onValueChange("off"));
    await act(() => view.action(level ? "Save level for Scout" : "Apply to Scout").props.onPress());
    const updated = row({ revision: "10", ...(level ? { level: "deep" } : { setting: "off", uses: "developer" }) });
    if (level) await fixture.answer("set-level", { ...worker([]), revision: "10", level: "deep" });
    else await fixture.answer("set-mode", { worker: updated });
    await fixture.answer("list", claudeStore());
    await fixture.refuse("routing", "offline");
    await act(() => view.action("Refresh routing").props.onPress());
    await fixture.answer("list", claudeStore());
    await fixture.answer("routing", preview([updated]));
    assert.equal(view.field("Level for Scout").props.value, "deep");
    assert.equal(view.field("Routing for Scout").props.value, "off");
    assert.equal(view.action("Save level for Scout").props.disabled, level);
    assert.equal(view.action("Apply to Scout").props.disabled, !level);
    await view.unmount();
  });
}

test("a changed snapshot and failed refresh lock model and tier drafts until retry", async () => {
  const fixture = rpc();
  const props = { targetRevision: "t", disabled: false, snapshot: claudeStore() };
  const view = await mount(AutomaticRouting, props);
  await fixture.answer("routing", preview([row()]));
  await act(() => view.action("Edit model defaults").props.onPress());
  await act(() => view.field("Standard · Claude Code model").props.onChangeText("manual-test"));
  await act(() => view.action("Edit pool order").props.onPress());
  await act(() => view.field("Add account to pool order").props.onValueChange(id("b")));
  await act(() => view.rendered.update(React.createElement(AutomaticRouting, { ...props, snapshot: claudeStore() })));
  assert.equal(view.action("Save pool order").props.disabled, true);
  await act(() => view.action("Refresh routing").props.onPress());
  await fixture.answer("list", claudeStore());
  await fixture.refuse("routing", "offline");
  assert.equal(view.action("Save model defaults").props.disabled, true);
  assert.equal(view.action("Save pool order").props.disabled, true);
  await act(() => view.action("Refresh routing").props.onPress());
  await fixture.answer("list", claudeStore());
  await fixture.answer("routing", preview([row()]));
  assert.equal(view.field("Standard · Claude Code model").props.initialValue, "manual-test");
  await act(() => view.action("Save pool order").props.onPress());
  assert.deepEqual(fixture.last("pool").input.tiers, [[id("b")]]);
  await view.unmount();
});

test("Hosted GitHub edits target one read-only owner and refresh the owner list", async () => {
  const fixture = rpc();
  const view = await mount(HostedCredentials, { targetRevision: "t", disabled: false });
  await fixture.answer("setup.credentials.status", {
    profile: { stored: true, github_login: "example-user", git_name: null, git_email: null, github_token: true, git_signing_key: true, via_profile: true, op_token: true, codex_login: false, models: [], paseo_github_owners: [], paseo_github_read_token: false }, delegation: null,
  });
  await act(() => view.action("Update daemon credentials").props.onPress());
  await act(() => view.field("Daemon GitHub owner").props.onChangeText("Example-Org"));
  const tokenField = () => view.field("Daemon GitHub read token");
  const save = () => view.action("Save GitHub read token");
  const namedInput = tokenField();
  await act(() => namedInput.props.onChangeText("github_pat_scoped"));
  assert.equal(save().props.disabled, false);
  await act(() => view.field("Daemon GitHub owner").props.onChangeText(""));
  assert.ok(tokenField() !== namedInput);
  assert.equal(save().props.disabled, true);
  await act(() => save().props.onPress());
  assert.equal(fixture.last("setup.credentials.set"), undefined);
  await act(() => view.field("Daemon GitHub owner").props.onChangeText("Example-Org"));
  for (const value of ["github_pat_first", "github_pat_next", null]) {
    if (value) await act(() => view.field("Daemon GitHub read token").props.onChangeText(value));
    await act(() => view.action(value ? "Save GitHub read token" : "Clear GitHub read token").props.onPress());
    const input = fixture.last("setup.credentials.set").input;
    assert.equal(input.github_owner, "example-org");
    assert.ok(input.github_read_token === value);
    await fixture.answer("setup.credentials.set", {
      credential_presence: { github_read_token: false, github_owners: value ? ["example-org"] : [], via_profile: false, op_token: false },
    });
    assert.ok(view.text().includes(value ? "Daemon GitHub owners: example-org" : "Daemon GitHub owners: none"));
    assert.doesNotMatch(view.text(), /github_pat_(first|next)/);
  }
  await view.unmount();
});

test("Accounts edits max_data_tier and Routing edits worker data_tier and explains data_tier_denied", async () => {
  const fixture = rpc();
  const grokAcct = account("g", { provider: "grok", alias: "Personal Grok", status: "ready" });
  const initialStore = { enabled: true, revision: "3", accounts: [grokAcct] };
  const accountsView = await mount(HostedWorkAccounts, { targetRevision: "t", disabled: false });
  await fixture.answer("list", initialStore);
  await act(() => accountsView.action("Manage Personal Grok").props.onPress());
  await act(() => accountsView.field("Data tier clearance for Personal Grok").props.onValueChange("private"));
  await act(() => accountsView.action("Save data tier for Personal Grok").props.onPress());
  assert.deepEqual(fixture.last("set-account-tier").input, {
    targetRevision: "t", revision: "3", account: id("g"), max_data_tier: "private",
  });
  await fixture.answer("set-account-tier", {
    enabled: true, revision: "4", accounts: [{ ...grokAcct, max_data_tier: "private" }],
  });
  assert.match(accountsView.text(), /cleared up to private repos/i);
  await accountsView.unmount();

  const routingFixture = rpc();
  const blockedRow = row({ setting: "auto", uses: "auto", accounts: [], reason: "data_tier_denied" });
  const routingView = await mount(AutomaticRouting, { targetRevision: "t", disabled: false, snapshot: initialStore });
  await routingFixture.answer("routing", preview([blockedRow]));
  assert.match(routingView.text(), /not cleared|cleared for this agent's data sensitivity tier/i);
  await act(() => routingView.action("Edit Scout").props.onPress());
  await act(() => routingView.field("Data sensitivity tier for Scout").props.onValueChange("public"));
  await act(() => routingView.action("Save data tier for Scout").props.onPress());
  assert.deepEqual(routingFixture.last("set-data-tier").input, {
    targetRevision: "t", agent: AGENT, revision: "9", data_tier: "public",
  });
  await routingFixture.answer("set-data-tier", { ...worker([]), revision: "10", data_tier: "public" });
  await routingFixture.answer("list", initialStore);
  await routingFixture.answer("routing", preview([row({ revision: "10", data_tier: "public", accounts: [id("g")] })]));
  assert.match(routingView.text(), /Public repos only data tier saved/);
  await routingView.unmount();
});
