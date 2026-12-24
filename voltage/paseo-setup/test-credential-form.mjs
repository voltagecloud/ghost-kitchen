import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");
const root = await mkdtemp(join(tmpdir(), "buzz-credential-form-test-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "setup.cjs");
const hostUI = ["SettingsAction", "SettingsCard", "SettingsRow", "SettingsSection",
  "SettingsSelect", "SettingsSwitch", "TextInput"];
const siblings = {
  "./bundle-updates": "BundleUpdates", "./workspace-requests": "WorkspaceRequestInbox",
  "./registered-settings": "RegisteredSettingsEditor", "./agent-settings": "AgentSettingsEditor",
  "./agents": "Agents", "./channel-agents": "ChannelAgents", "./channel-members": "ChannelMembers",
  "./workspaces": "Workspaces", "./new-workspace": "NewWorkspace", "./team-channel": "TeamChannel",
};
await build({
  entryPoints: [fileURLToPath(new URL("./client/setup.tsx", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
  plugins: [{ name: "credential-form-host", setup(builder) {
    builder.onResolve({ filter: /^react(?:\/jsx-runtime)?$/ }, ({ path }) => ({ path: load.resolve(path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(?:\/ui)?)$/ }, ({ path }) => ({ path, namespace: "host" }));
    builder.onResolve({ filter: /^\.\// }, ({ path, importer }) => {
      if (importer.endsWith("/client/setup.tsx") && siblings[path]) return { path, namespace: "sibling" };
    });
    builder.onLoad({ filter: /.*/, namespace: "sibling" }, ({ path }) => ({ contents: `export const ${siblings[path]} = () => null;` }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({
      loader: "js",
      contents: path === "react-native" ? 'export const Pressable = "Pressable"; export const Text = "Text"; export const View = "View";' :
        path.endsWith("/ui") ? `
          import { createElement, useState } from "react";
          ${hostUI.map(name => `export const ${name} = "${name}";`).join("\n")}
          export function copyText() {}
          export function SettingsInput({ initialValue, onChangeText, ...props }) {
            const [value, setValue] = useState(initialValue);
            return createElement("SettingsInput", {
              ...props, value, onChangeText(next) { setValue(next); onChangeText(next); },
            });
          }
        ` : `
          export const useSettings = () => ({ status: "ready", revision: "fixture", values: {} });
          export function useRpc(contract) { return globalThis.__credentialFormFixture[contract.name]; }
          export async function openExternalUrl() {}
        `,
    }));
  } }],
});
const { BuzzSetup } = load(output);
// The real setup server, with a stub in place of the Ghost Kitchen CLI.
const serverOutput = join(root, "server.mjs");
await build({
  entryPoints: [fileURLToPath(new URL("./server/setup.ts", import.meta.url))],
  outfile: serverOutput, bundle: true, platform: "node", format: "esm",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
  plugins: [{ name: "credential-form-server", setup(builder) {
    builder.onResolve({ filter: /^(@getpaseo\/plugin|\.\/buzz)$/ }, ({ path }) => ({ path, namespace: "server-host" }));
    builder.onLoad({ filter: /.*/, namespace: "server-host" }, ({ path }) => ({
      contents: path === "./buzz"
        ? "export const cleanupWarningPending = () => false; export const configured = () => true; export const runBuzz = (...args) => globalThis.__credentialFormCli(...args); export const derivePublicKey = async () => \"a\".repeat(64); export const hostedOwner = () => null; export const runHostedBuzz = async () => { throw new Error(\"not hosted\"); }; export const hostedManager = async () => { throw new Error(\"not hosted\"); };"
        : "export const defineRpc = x => x; export const defineSettings = x => x; export const defineSubscription = x => x;",
    }));
  } }],
});
const { default: contributeServer } = await import(pathToFileURL(serverOutput).href);

const gitName = "Git name";
const gitEmail = "Git email";
const viaToml = "Paseo read-only via TOML configuration";
const viaToken = "Paseo read-only vault token";
const renderSetup = async t => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  let rendered;
  t.after(async () => {
    if (rendered) await act(() => rendered.unmount());
    delete globalThis.__credentialFormFixture;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  });
  await act(async () => { rendered = create(React.createElement(BuzzSetup, { theme: { colors: { foreground: "#111" } } })); });
  const by = (type, attribute, value) => rendered.root.findAllByType(type).find(node => node.props[attribute] === value);
  const input = label => by("SettingsInput", "label", label) ?? by("TextInput", "accessibilityLabel", label);
  const action = (label, description) => rendered.root.findAllByType("SettingsAction").find(node =>
    node.props.actionLabel === label && (!description || node.props.label.includes(description)));
  return {
    input, action,
    section: title => by("SettingsSection", "title", title),
    refresh: () => act(async () => { t.mock.timers.tick(1500); }),
    type: (label, value) => act(() => input(label).props.onChangeText(value)),
    press: (label, description) => act(() => action(label, description).props.onPress()),
    toggle: (label, value) => act(() => by("SettingsSwitch", "label", label).props.onValueChange(value)),
    switchValue: label => by("SettingsSwitch", "label", label).props.value,
    row: label => by("SettingsRow", "label", label),
    text: () => rendered.root.findAllByType("Text").map(node => node.children.join(" ")).join("\n"),
  };
};

const setupFixture = async (t, profileChanges = {}) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const current = {
    configured: true, identity: { source: "saved", pubkey: "a".repeat(64) },
    targetRevision: "first", admission: "admitted", channels: [], workspaces: [], agents: [],
    job: null, credentialSetup: null, profile: {
      stored: true, github_token: true, git_signing_key: true, via_profile: true, op_token: true,
      git_name: "Ada Fixture", git_email: "ada@example.test", codex_login: true,
      models: ["codex_access_token"], paseo_via_profile: true, paseo_op_token: true,
      paseo_github_read_token: false, ...profileChanges,
    },
  };
  const requests = [];
  globalThis.__credentialFormFixture = {
    "setup.status": async () => structuredClone(current),
    "setup.invited-teams": async () => [],
    "setup.start": async request => {
      requests.push(request);
      const setupId = randomUUID();
      current.credentialSetup = { id: setupId, phase: "running" };
      current.job = { phase: "running", serial: requests.length * 2, message: "Setting up Ghost Kitchen…" };
      return { accepted: true, setupId };
    },
  };
  const form = await renderSetup(t);
  const finish = async (phase, admission = "admitted") => {
    current.credentialSetup = { ...current.credentialSetup, phase };
    current.job = { ...current.job, phase, serial: current.job.serial + 1 };
    current.admission = admission;
    await form.refresh();
  };
  return { ...form, current, requests, finish };
};

// Renders the form against the real setup server. `cli` answers each Ghost Kitchen CLI call.
const serverFixture = async (t, cli) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const previousKey = process.env.BUZZ_PRIVATE_KEY;
  process.env.BUZZ_PRIVATE_KEY = "1".repeat(64);
  globalThis.__credentialFormCli = async (args, input) => cli(args, input);
  const handlers = {};
  const dispose = contributeServer({
    registerSettings: () => ({
      subscribe: () => () => {},
      read: async () => ({ status: "ready", revision: "fixture", values: { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: root } }),
    }),
    // Paseo parses each request and reply with the contract's schemas.
    handle: (rpc, handler) => { handlers[rpc.name] = async input => rpc.output.parseAsync(await handler(await rpc.input.parseAsync(input))); },
  });
  t.after(() => {
    dispose();
    delete globalThis.__credentialFormCli;
    if (previousKey === undefined) delete process.env.BUZZ_PRIVATE_KEY;
    else process.env.BUZZ_PRIVATE_KEY = previousKey;
  });
  globalThis.__credentialFormFixture = handlers;
  const form = await renderSetup(t);
  // Poll status until the setup job ends, as the open screen does.
  const settle = async () => {
    for (let poll = 0; poll < 20; poll++) {
      await form.refresh();
      if ((await handlers["setup.status"]({})).job?.phase !== "running") return form.refresh();
    }
    assert.fail("Setup job did not end");
  };
  return { ...form, settle, handlers };
};

test("setup retains fields and removals through acceptance, pending admission and failure, then clears on its own success", async t => {
  const form = await setupFixture(t);
  await form.press("Show read-only credentials");
  await form.type("Agent GitHub token", "github_pat_fixture");
  await form.press("Clear", "Paseo via");
  await form.press("Disconnect", "ChatGPT");
  await form.press("Run setup");
  assert.equal(form.input("Agent GitHub token").props.value, "github_pat_fixture");
  assert.equal(form.action("Run setup").props.disabled, true);
  assert.ok(form.action("Keep", "Paseo via"));
  await form.finish("error", "pending");
  assert.equal(form.action("Run setup"), undefined);
  form.current.admission = "admitted";
  form.current.job = { phase: "done", serial: 10, message: "Unrelated job completed" };
  await form.refresh();
  assert.equal(form.input("Agent GitHub token").props.value, "github_pat_fixture");
  assert.ok(form.action("Keep", "Paseo via"));
  assert.ok(form.action("Keep sign-in"));
  await form.press("Run setup");
  assert.equal(form.requests[1].credentials.github_token, "github_pat_fixture");
  assert.equal(form.requests[1].removeDaemonVia, true);
  assert.equal(form.requests[1].disconnectChatgpt, true);
  await form.finish("done");
  assert.equal(form.input("Agent GitHub token").props.value, "");
  assert.ok(form.action("Clear", "Paseo via"));
  assert.ok(form.action("Disconnect", "ChatGPT"));
});

test("target change clears both via fields and all removal choices", async t => {
  const form = await setupFixture(t, { paseo_github_read_token: true });
  await form.press("Show read-only credentials");
  await form.type(viaToml, "[services.fixture]");
  await form.type(viaToken, "ops_fixture");
  await form.press("Remove", "separate daemon GitHub");
  await form.press("Remove", "Codex workspace access token");
  await form.press("Disconnect", "ChatGPT");
  form.current.targetRevision = "second";
  await form.refresh();
  assert.equal(form.input(viaToml), undefined);
  await form.press("Show read-only credentials");
  assert.equal(form.input(viaToml).props.value, "");
  assert.equal(form.input(viaToken).props.value, "");
  await form.press("Run setup");
  assert.deepEqual(form.requests[0].credentials, {});
  assert.deepEqual(form.requests[0].removeModels, []);
  assert.equal(form.requests[0].removeDaemonGithub, false);
  assert.equal(form.requests[0].disconnectChatgpt, false);
});

test("half-entered via pairs, and Git identity pairs for a new profile, block the action in either direction", async t => {
  const form = await setupFixture(t, { stored: false });
  await form.type("Agent GitHub token", "github_pat_fixture");
  await form.type("Agent 1Password service account token", "ops_fixture");
  await form.press("Show read-only credentials");
  for (const [field, message] of [
    [gitName, /Enter both Git name and email for a new profile/], [gitEmail, /Enter both Git name and email for a new profile/],
    [viaToml, /Enter both Paseo via TOML and its dedicated vault token/],
    [viaToken, /Enter both Paseo via TOML and its dedicated vault token/],
  ]) {
    if (field === viaToml) {
      await form.type(gitName, "Ada");
      await form.type(gitEmail, "ada@example.test");
    }
    await form.type(field, "fixture");
    assert.equal(form.action("Run setup").props.disabled, true);
    assert.match(form.text(), message);
    await form.press("Run setup");
    assert.equal(form.requests.length, 0);
    await form.type(field, " ");
    assert.equal(form.action("Run setup").props.disabled, field === gitName || field === gitEmail);
  }
});

test("a stored profile accepts a Git name or email alone, as the CLI and manager do", async t => {
  const form = await setupFixture(t);
  await form.type(gitEmail, "ada-new@example.test");
  assert.equal(form.action("Run setup").props.disabled, false);
  assert.doesNotMatch(form.text(), /Enter both Git name and email/);
  assert.ok(form.row("Git email · replace"));
  assert.ok(form.row("14 fields unchanged"));
  await form.press("Run setup");
  assert.deepEqual(form.requests[0].credentials, { git_email: "ada-new@example.test" });
});

test("another setup's result never clears this client's draft", async t => {
  const form = await setupFixture(t);
  await form.type("Agent GitHub token", "github_pat_fixture");
  await form.toggle("Replace the agents’ GitHub signing key", true);
  await form.press("Run setup");
  // Another client's setup replaced the tracked result before this one was seen.
  form.current.credentialSetup = { id: randomUUID(), phase: "done" };
  form.current.job = { ...form.current.job, phase: "done", serial: form.current.job.serial + 1 };
  await form.refresh();
  assert.equal(form.input("Agent GitHub token").props.value, "github_pat_fixture");
  assert.equal(form.switchValue("Replace the agents’ GitHub signing key"), true);
});

for (const pending of ["admission", "codex_login_pending", "gateway_pending"])
test(`saved setup clears the draft and keeps the signing key while waiting for ${pending}`, async t => {
  const profile = {
    stored: true, github_login: "ada-fixture", git_name: "Ada Fixture", git_email: "ada@example.test",
    github_token: true, git_signing_key: true, via_profile: true, op_token: true, codex_login: null, models: [],
  };
  const reply = value => ({ code: 0, stdout: JSON.stringify(value), stderr: "" });
  const setups = [];
  const form = await serverFixture(t, (args, input) => {
    if (args[1] === "onboarding") return reply({ channels: [], agents: [], gateway_admitted: pending === "codex_login_pending" || profile.gateway_pubkey === "e".repeat(64) });
    if (args[1] === "profile") return reply(profile);
    if (args[1] === "workspace") return reply([]);
    if (args[1] !== "setup") return { code: 1, stdout: "", stderr: "" };
    const credentials = JSON.parse(input);
    setups.push({ args, credentials });
    // The CLI's refusal for both credentials of one provider, before any manager call.
    if (credentials.codex_access_token && credentials.openai_api_key)
      return { code: 1, stdout: "", stderr: "Error: enter only one of codex_access_token and openai_api_key" };
    profile.gateway_pubkey = "d".repeat(64);
    const result = reply({ gateway_pubkey: profile.gateway_pubkey, signing_key_to_add: "ssh-ed25519 PUBLIC_FIXTURE",
      channels: { admitted: pending === "codex_login_pending" }, [pending]: true });
    if (pending !== "admission") result.code = 1;
    return result;
  });
  await form.press("Check Ghost Kitchen access");
  await form.type("Codex workspace access token", "codex_fixture");
  await form.type("OpenAI Platform API key", "sk_fixture");
  await form.toggle("Replace the agents’ GitHub signing key", true);
  await form.toggle("Manage channel admins", false);
  await form.press("Run setup");
  await form.settle();
  // A refused CLI call applied nothing, so the draft stays for the retry.
  assert.match(form.text(), /Enter only one of Codex workspace access token and OpenAI Platform API key\./);
  assert.equal(form.input("Codex workspace access token").props.value, "codex_fixture");
  assert.equal(form.switchValue("Replace the agents’ GitHub signing key"), true);
  await form.type("OpenAI Platform API key", "");
  await form.press("Run setup");
  await form.settle();
  assert.match(form.text(), pending === "admission" ? /Setup was saved, but gateway access is no longer confirmed/
    : pending === "codex_login_pending" ? /To finish ChatGPT setup/ : /Gateway setup failed/);
  assert.ok(form.action("Copy GitHub signing key"));
  assert.equal(form.action("Show pairing QR code"), undefined);
  assert.equal(form.input("Codex workspace access token"), undefined);
  await form.press("Open maintenance");
  await form.press("Edit enrollment and credentials");
  assert.equal(form.input("Codex workspace access token").props.secureTextEntry, true);
  assert.match(form.input(gitName).props.hint, /Stored status is configured/);
  assert.doesNotMatch(form.input(gitName).props.hint, /Ada Fixture/);
  assert.equal(form.input("Codex workspace access token").props.value, "");
  assert.equal(form.switchValue("Replace the agents’ GitHub signing key"), false);
  // The instructed retry keeps the signing key that was just shown for GitHub.
  await form.toggle("Update stored credentials", true);
  await form.press("Run setup");
  await form.settle();
  assert.deepEqual(setups.map(({ args }) => args.includes("--replace-signing-key")), [true, true, false]);
  assert.equal(setups[1].credentials.codex_access_token, "codex_fixture");
  assert.deepEqual(setups[2].credentials, {});
  if (pending === "gateway_pending") {
    assert.ok(setups[2].args.includes("--gateway-permission=none"));
    profile.gateway_pubkey = null;
    await form.handlers["setup.access"]({});
    assert.deepEqual((await form.handlers["setup.status"]({})).pendingPermissions, []);
    // Another open client has no local edits. The server must retain the reduction.
    const { targetRevision } = await form.handlers["setup.status"]({});
    await form.handlers["setup.start"]({ operation: "setup", targetRevision, credentials: {},
      gatewayPermissions: null, update: true, replaceSigningKey: false });
    await form.settle();
    assert.ok(setups[3].args.includes("--gateway-permission=none"));
    assert.ok(setups[3].args.includes("--expected-gateway=" + "d".repeat(64)));
    profile.gateway_pubkey = "e".repeat(64);
    profile.codex_login_pending = false;
    await form.handlers["setup.access"]({});
    await form.settle();
    assert.ok(form.action("Show pairing QR code"));
  }
  if (pending === "codex_login_pending") {
    profile.codex_login_pending = false;
    await form.handlers["setup.access"]({});
    await form.settle();
    assert.ok(form.action("Show pairing QR code"));
  }
});

test("Sandbox vault references warn while allowing submission", async t => {
  const form = await setupFixture(t);
  await form.press("Show read-only credentials");
  await form.type(viaToken, "ops_fixture");
  await form.type(viaToml, 'token = "op://Example%20Agents/Fixture/token"');
  assert.match(form.text(), /references a Sandbox vault/);
  assert.equal(form.action("Run setup").props.disabled, false);
  await form.type(viaToml, "token = 'op://Fixture Vault/Item/token'");
  assert.doesNotMatch(form.text(), /references a Sandbox vault/);
  await form.type("Sandbox via TOML configuration", 'token = "op://fixture vault/Other/token"');
  assert.match(form.text(), /references a Sandbox vault/);
});

test("stored-profile preview covers separate and paired changes, preserves state and describes when edits take effect", async t => {
  const form = await setupFixture(t);
  await form.press("Show read-only credentials");
  assert.equal(form.action("Remove", "separate daemon GitHub"), undefined);
  assert.equal(form.action("Remove", "OpenAI Platform API key"), undefined);
  await form.type("Agent GitHub token", "github_pat_fixture");
  await form.type("Paseo GitHub read token", "github_pat_daemon_fixture");
  await form.type("OpenAI Platform API key", "sk_fixture");
  await form.press("Clear", "Paseo via");
  for (const label of [
    "Agent GitHub token · replace", "Paseo GitHub read token · set", "8 fields unchanged",
    "OpenAI Platform API key · set",
    "Codex workspace access token · remove", "ChatGPT device sign-in · remove",
    "Paseo read-only via TOML configuration · remove", "Paseo read-only vault token · remove",
    "Owner identity, gateway pairing, and channel state are kept.",
  ]) assert.ok(form.row(label), label);
  assert.ok(form.row("Agent credential changes take effect in new Sandbox sessions. Ask the operator to restart the daemon after changes to its GitHub read token, Claude subscription token, or Codex workspace access token. Mounted daemon via credentials refresh automatically."));
  await form.press("Keep", "Paseo via");
  assert.ok(form.row("10 fields unchanged"));
  assert.equal(form.row("Paseo read-only vault token · remove"), undefined);
});

test("the three OpenAI paths have distinct labels and new setup can defer model credentials", async t => {
  const form = await setupFixture(t, { stored: false });
  assert.equal(form.input(viaToml), undefined);
  assert.equal(form.input("Codex workspace access token"), undefined);
  assert.equal(form.input("Sandbox via TOML configuration"), undefined);
  assert.equal(form.action("Run setup").props.disabled, true);
  assert.match(form.row("Still needed").props.hint, /Git name, Git email/);
  await form.press("Run setup");
  assert.equal(form.requests.length, 0);
  assert.ok(form.action("Review permissions"));
  await form.press("Review permissions");
  assert.match(form.text(), /Hosted channel permissions/);
  await form.press("Customize Sandbox via");
  assert.ok(form.input("Sandbox via TOML configuration"));
  await form.press("Add model credentials");
  assert.match(form.input("Codex workspace access token").props.hint, /ChatGPT workspace admin .* Codex scope/);
  assert.match(form.input("OpenAI Platform API key").props.hint, /OpenAI Platform/);
  assert.equal(form.action("Sign in with ChatGPT", "ChatGPT device sign-in").props.disabled, true);
  assert.match(form.text(), /Optional model credentials/);
  assert.ok(form.row("You can finish setup without model credentials and add them later. Choose a Claude subscription token or an Anthropic API key. For OpenAI, choose a Codex workspace access token, an OpenAI Platform API key, or ChatGPT device sign-in. Switching replaces the previous credential for that provider."));
  await form.type("Agent GitHub token", "github_pat_fixture");
  await form.type(gitName, "Ada Fixture");
  await form.type(gitEmail, "ada@example.test");
  await form.type("Agent 1Password service account token", "ops_fixture");
  await form.press("Run setup");
  assert.deepEqual(Object.keys(form.requests[0].credentials).sort(), ["git_email", "git_name", "github_token", "op_token"]);
});


test("cleanup warning leaves successful enrollment applied and clears its credential draft", async t => {
  const form = await setupFixture(t);
  await form.type("Agent GitHub token", "github_pat_fixture");
  await form.press("Run setup");
  form.current.cleanupWarning = true;
  await form.finish("done");
  assert.equal(form.input("Agent GitHub token").props.value, "");
  assert.equal(form.requests.length, 1);
  assert.match(form.text(), /do not repeat a successful setup/);
  assert.match(form.text(), /code: cli_cleanup/);
});

test("Day-2 ready daemon uses Save credential changes and flags daemon-restart edits", async t => {
  const form = await setupFixture(t);
  form.current.gatewayState = "ready";
  form.current.gateway = { pubkey: "d".repeat(64), admitted: true, permissions: ["channel-create"] };
  await form.refresh();
  await form.press("Edit enrollment and credentials");
  assert.ok(form.action("Save credential changes"));
  assert.equal(form.action("Run setup"), undefined);
  await form.press("Show read-only credentials");
  await form.type("Paseo GitHub read token", "github_pat_daemon_fixture");
  assert.match(form.text(), /Daemon restart required after saving/);
  await form.press("Save credential changes");
  assert.deepEqual(form.requests[0].credentials, { paseo_github_read_token: "github_pat_daemon_fixture" });
});

const readyDaemon = async (t, permissions = ["channel-create"]) => {
  const form = await setupFixture(t);
  form.current.gatewayState = "ready";
  form.current.gateway = { pubkey: "d".repeat(64), admitted: true, permissions };
  await form.refresh();
  return form;
};
const reviewFromChannels = form => form.press("Review permissions", "hosted daemon can do for you");

test("returning user reaches Review permissions from channel management and saves a permission-only edit", async t => {
  const form = await readyDaemon(t);
  assert.match(form.action("Review permissions", "hosted daemon can do").props.hint, /Current grant: Create channels/i);
  await form.press("Manage channels and agents");
  await reviewFromChannels(form);
  const section = form.section("Channels and agents");
  assert.ok(section.findAllByType("SettingsSwitch").some(node => node.props.label === "Manage channel members"));
  assert.match(form.text(), /Hosted channel permissions/);
  assert.ok(form.action("Save credential changes"), "nothing changed yet");
  await form.toggle("Manage channel members", true);
  assert.equal(form.action("Save credential changes"), undefined);
  assert.equal(form.action("Run setup"), undefined);
  assert.ok(section.findAllByType("SettingsAction").includes(form.action("Save permissions")));
  assert.match(form.action("Save permissions").props.label, /Stored credentials stay as they are/);
  assert.match(form.row("What changes on save").props.hint, /The grant changes from Create channels and workspaces to Create channels and workspaces, Manage channel members/);
  await form.press("Save permissions");
  assert.deepEqual(form.requests[0].gatewayPermissions, ["channel-create", "channel-members"]);
  assert.deepEqual(form.requests[0].credentials, {});
  assert.equal(form.requests[0].update, false);
});

test("a mixed draft is labeled as both and lists pending credential changes before save", async t => {
  const form = await readyDaemon(t);
  await form.press("Edit enrollment and credentials");
  await form.press("Show read-only credentials");
  await form.type("Paseo GitHub read token", "github_pat_daemon_fixture");
  assert.ok(form.action("Save credential changes"), "credentials only keeps its label");
  await reviewFromChannels(form);
  await form.toggle("Manage channel members", true);
  assert.equal(form.action("Save permissions"), undefined);
  assert.match(form.row("Also saving").props.hint, /Paseo GitHub read token · set/);
  await form.press("Save credentials and permissions");
  assert.deepEqual(form.requests[0].credentials, { paseo_github_read_token: "github_pat_daemon_fixture" });
  assert.deepEqual(form.requests[0].gatewayPermissions, ["channel-create", "channel-members"]);
});

test("reviewing without changing, and undoing a change, keep the grant and the credential label", async t => {
  const form = await readyDaemon(t, ["channel-create", "channel-members"]);
  await reviewFromChannels(form);
  assert.match(form.row("What changes on save").props.hint, /Nothing about channel permissions/);
  await form.toggle("Manage channel members", false);
  assert.ok(form.action("Save permissions"));
  await form.toggle("Manage channel members", true);
  assert.ok(form.action("Save credential changes"), "same set again is no permission change");
  await form.press("Save credential changes");
  assert.deepEqual(form.requests[0].credentials, {});
  assert.deepEqual(form.requests[0].gatewayPermissions, ["channel-create", "channel-members"], "untouched grants survive");
});

test("an unreadable grant is shown as unknown, not none, and replacing it is called out", async t => {
  const none = await readyDaemon(t, []);
  assert.match(none.action("Review permissions", "hosted daemon can do").props.hint, /Current grant: none/);
  const form = none;
  form.current.gateway = { pubkey: "d".repeat(64), admitted: true };
  await form.refresh();
  assert.match(form.action("Review permissions", "hosted daemon can do").props.hint, /Current grant: unknown/);
  await reviewFromChannels(form);
  assert.equal(form.row("Your current grant could not be read."), undefined, "no warning while untouched");
  await form.toggle("Manage channel members", true);
  assert.ok(form.row("Your current grant could not be read."));
  assert.ok(form.action("Save permissions"));
});

const can = form => form.row("What your hosted assistant can do").props.hint;

test("assistant summary: an unreadable grant is unknown, never nothing", async t => {
  const form = await readyDaemon(t, []);
  form.current.gateway = { pubkey: "d".repeat(64), admitted: true };
  await form.refresh();
  await reviewFromChannels(form);
  assert.match(can(form), /Unknown: the current grant could not be read/);
  assert.doesNotMatch(can(form), /nothing while this host is offline|After saving/);
});

test("assistant summary: an empty grant only describes channel permissions, and a draft is described separately as unsaved", async t => {
  const form = await readyDaemon(t, []);
  await reviewFromChannels(form);
  assert.match(can(form), /Right now it has none of these three channel permissions/);
  assert.doesNotMatch(can(form), /Unknown|After saving/);
  await form.toggle("Manage channel members", true);
  assert.match(can(form), /Right now it has none of these three channel permissions/);
  assert.match(can(form), /After saving it could see and change who is in your channels/);
});

test("assistant summary: current abilities stay those of the saved grant while a draft adds more", async t => {
  const form = await readyDaemon(t, ["channel-create"]);
  await reviewFromChannels(form);
  await form.toggle("Manage channel members", true);
  assert.match(can(form), /Right now it can create private channels you own\.[^]*After saving it could create private channels you own; see and change/);
});

test("a draft removing the last channel permission does not imply the gateway is disabled", async t => {
  const form = await readyDaemon(t);
  await reviewFromChannels(form);
  await form.toggle("Create channels and workspaces", false);
  assert.match(can(form), /After saving it would have none of these three channel permissions/);
});

test("refresh keeps an explicit draft and the user can restore a newly readable permission", async t => {
  const form = await readyDaemon(t);
  delete form.current.gateway.permissions;
  await form.refresh();
  await reviewFromChannels(form);
  await form.toggle("Manage channel members", true);
  assert.match(form.row("Your current grant could not be read.").props.error, /Refresh keeps your draft/);
  form.current.gateway.permissions = ["channel-create"];
  await form.refresh();
  assert.equal(form.switchValue("Create channels and workspaces"), false);
  await form.toggle("Create channels and workspaces", true);
  await form.press("Save permissions");
  assert.deepEqual(form.requests[0].gatewayPermissions, ["channel-members", "channel-create"]);
});

test("the permissions summary never says that switching everything off disables delegation or agent prompts", async t => {
  const form = await readyDaemon(t, ["channel-members"]);
  await reviewFromChannels(form);
  await form.toggle("Manage channel members", false);
  assert.match(can(form), /Right now it can see and change who is in your channels/);
  assert.match(can(form), /After saving it would have none of these three channel permissions/);
  assert.match(can(form), /delegation stays active and your agents’ prompts are unchanged/);
  assert.doesNotMatch(can(form), /do nothing|disabled|stops/);
});

for (const operation of ["add", "replace", "remove"]) {
  test(`owner GitHub token: ${operation} one owner without showing the value`, async t => {
    const form = await setupFixture(t, { github_token_owners: operation === "add" ? [] : ["example-org"] });
    form.current.gatewayState = "ready";
    form.current.gateway = { pubkey: "d".repeat(64), admitted: true, permissions: ["channel-create"] };
    await form.refresh();
    await form.press("Edit enrollment and credentials");
    assert.ok(form.row(`Owners with a stored token: ${operation === "add" ? "none" : "example-org"}`));
    if (operation === "remove") await form.press("Remove", "Stored token for example-org");
    else {
      await form.type("Token owner", "Example-Org");
      assert.equal(form.action("Save credential changes").props.disabled, true);
      await form.type("Owner GitHub token", "github_pat_fixture");
    }
    assert.ok(form.row(`Agent GitHub token for example-org · ${{ add: "set", replace: "replace", remove: "remove" }[operation]}`));
    assert.doesNotMatch(form.text(), /github_pat_fixture/);
    await form.press("Save credential changes");
    assert.deepEqual(form.requests[0].credentials, {
      github_owner: operation === "remove" ? "example-org" : "Example-Org",
      github_owner_token: operation === "remove" ? "CLEAR" : "github_pat_fixture",
    });
    assert.equal(form.requests[0].update, true);
  });
}

test("Keep drops a pending owner token removal", async t => {
  const form = await setupFixture(t, { github_token_owners: ["example-org"] });
  await form.press("Remove", "Stored token for example-org");
  await form.press("Keep", "token for example-org");
  await form.press("Run setup");
  assert.deepEqual(form.requests[0].credentials, {});
});
