import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

// The Ghost Kitchen Setup surface, bundled with its real React, Zod and contracts.
// Host UI components become named placeholders; useRpc answers from the
// fixture below after parsing with the contract, as Paseo's client does.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");

const root = await mkdtemp(join(tmpdir(), "buzz-setup-identity-client-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "setup.cjs");
const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect", "SettingsSwitch", "TextInput", "Combobox", "SidebarRow"];
await build({
  stdin: { contents: 'export { BuzzSetup } from "./setup"; export { WorkspaceRequestInbox } from "./workspace-requests"; export { WorkAccounts } from "./work-accounts"; export { firstChatStep } from "./first-chat";',
    resolveDir: fileURLToPath(new URL("./client/", import.meta.url)) },
  outfile: output, bundle: true, platform: "node", format: "cjs", jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
  plugins: [{ name: "host", setup(builder) {
    builder.onResolve({ filter: /^react(?:\/jsx-runtime)?$/ }, (args) => ({ path: load.resolve(args.path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(?:\/ui)?)$/ }, (args) => ({ path: args.path, namespace: "host" }));
    // A packaged release, so the bundle folder section renders.
    builder.onResolve({ filter: /shared\/release\.json$/ }, () => ({ path: "release", namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: path === "react-native" ? 'export const Pressable = "Pressable"; export const View = "View"; export const Text = "Text";'
      : path.endsWith("/ui")
      ? hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n") + "\nexport const copyText = async (text) => { globalThis.__setupClipboard.push(text); };"
      : path === "release" ? "export default { sourceRevision: 'a'.repeat(40), binarySha256: 'b'.repeat(64), platform: 'linux', arch: 'arm64' };"
      // Paseo's useRpc returns one stable function per contract; the status poll depends on it.
      : `const calls = new Map();
         export function useRpc(contract) {
           if (!calls.has(contract)) calls.set(contract, async (input) => contract.output.parseAsync(await globalThis.__setupFixture(contract.name, input)));
           return calls.get(contract);
         }
         export const openExternalUrl = async () => {};
         export function useSettings() { return globalThis.__hostSettings; }` }));
  } }],
});
const { BuzzSetup, WorkspaceRequestInbox, WorkAccounts, firstChatStep } = load(output);

const OWNER = "a1".repeat(32);
const status = (patch = {}) => ({
  configured: true, loginAvailable: false, loginReady: false, loginId: null, loginRunning: false,
  connection: { relay: "wss://relay.example", manager: "c".repeat(64) }, targetRevision: "revision-1",
  identity: null, admission: "unchecked", channels: [], workspaces: [], agents: [], gateway: null, gatewayState: "unchecked",
  readyWorkspace: null, profile: null, job: null, ...patch,
});
const flush = () => act(() => new Promise((resolve) => setImmediate(resolve)));

async function mount(answer, settings = {}, Component = BuzzSetup) {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  globalThis.__hostSettings = { status: "ready", revision: "1", values: { enabled: true, relay: "wss://relay.example", manager: "c".repeat(64), bundleDirectory: "/bundle" }, save: async () => true, ...settings };
  const calls = [];
  const clipboard = globalThis.__setupClipboard = [];
  globalThis.__setupFixture = async (name, input) => { calls.push({ name, input }); return answer(name, input); };
  let rendered;
  await act(() => { rendered = create(React.createElement(Component, { theme: { colors: { foreground: "#000", foregroundMuted: "#666" } } })); });
  await flush();
  const nodes = () => rendered.root.findAll((node) => typeof node.type === "string");
  const text = () => nodes().filter((node) => node.type === "Text").map((node) => [node.props.children].flat().join("")).join("\n");
  const alerts = () => nodes().filter((node) => node.type === "Text" && node.props.accessibilityRole === "alert").map((node) => [node.props.children].flat().join(""));
  const action = (actionLabel) => nodes().find((node) => node.type === "SettingsAction" && node.props.actionLabel === actionLabel);
  const input = (label) => nodes().find((node) => node.type === "SettingsInput" && node.props.label === label);
  return { calls, clipboard, nodes, text, alerts, action, input, unmount: () => act(() => rendered.unmount()) };
}

test("connection explains invalid fields and saves only public settings with the current revision", async () => {
  const saved = [];
  const view = await mount(() => status({ configured: false, connection: null }), {
    values: { enabled: false, bundleDirectory: "", manager: "", relay: "" },
    save: async (...args) => { saved.push(args); return false; },
  });
  try {
    const type = (label, value) => act(() => view.input(label).props.onChangeText(value));
    const enable = () => view.action("Enable setup");
    assert.match(view.text(), /Step 1 of 5/);
    assert.equal(enable().props.disabled, true);
    assert.match(enable().props.label, /full path/);
    await type("Ghost Kitchen relay URL", "https://relay.example");
    await type("Sandbox manager public key", "nsec1fixture");
    await type("Extracted Ghost Kitchen Setup bundle directory", "~/setup");
    for (const node of view.nodes().filter(node => node.type === "SettingsInput")) assert.ok(node.props.error);
    await act(() => enable().props.onPress());
    assert.equal(saved.length, 0);
    await type("Extracted Ghost Kitchen Setup bundle directory", "/home/me/Ghost Kitchen Setup");
    assert.match(enable().props.label, /relay URL/);
    for (const url of ["wss:///path", "wss://relay.example:99999", "wss://name@relay.example", "wss://relay.example/#private"]) {
      await type("Ghost Kitchen relay URL", url);
      assert.ok(view.input("Ghost Kitchen relay URL").props.error);
      assert.equal(enable().props.disabled, true);
    }
    await type("Ghost Kitchen relay URL", " wss://relay.example ");
    assert.match(enable().props.label, /manager public key/);
    await type("Sandbox manager public key", "B".repeat(64));
    assert.equal(enable().props.disabled, false);
    await act(async () => { enable().props.onPress(); });
    await flush();
    assert.deepEqual(saved, [[{ enabled: true, relay: "wss://relay.example", manager: "b".repeat(64), bundleDirectory: "/home/me/Ghost Kitchen Setup" }, "1"]]);
    assert.match(view.alerts()[0], /Could not save/);
    assert.equal(enable().props.disabled, false);
  } finally { await view.unmount(); }
});

test("broken settings offer a retry without exposing diagnostics or overwriting the host", async () => {
  let reloads = 0;
  const view = await mount(() => status({ configured: false }), {
    status: "invalid", error: "fixture-private", reload: async () => { reloads++; },
  });
  try {
    assert.equal(view.action("Enable setup"), undefined);
    assert.doesNotMatch(view.text(), /fixture-private/);
    await act(() => view.action("Reload settings").props.onPress());
    assert.equal(reloads, 1);
  } finally { await view.unmount(); }
});

test("reopening bundle repair discards hidden edits and saves the displayed directory", async () => {
  const saved = [];
  const view = await mount(() => status(), {
    save: async (values, revision) => { saved.push([values.bundleDirectory, revision]); return true; },
  });
  const press = label => act(() => view.action(label).props.onPress());
  const folder = () => view.input("Replacement bundle directory");
  try {
    await press("Repair bundle location");
    for (const edit of ["/other", ""]) {
      await act(() => folder().props.onChangeText(edit));
      assert.equal(view.action("Save bundle directory").props.disabled, !edit);
      await press("Hide bundle location");
      assert.equal(folder(), undefined);
      await press("Repair bundle location");
      assert.equal(folder().props.initialValue, "/bundle");
      assert.equal(view.action("Save bundle directory").props.disabled, false);
      await press("Save bundle directory");
      await flush();
      assert.deepEqual(saved.pop(), [folder().props.initialValue, "1"]);
    }
  } finally { await view.unmount(); }
});

test("cancel import discards the draft and neither creates nor copies an identity", async () => {
  const view = await mount(() => status());
  try {
    assert.match(view.text(), /Step 2 of 5/);
    assert.equal(view.input("Existing Ghost Kitchen private key"), undefined);
    assert.equal(view.input("Replacement bundle directory"), undefined);
    await act(() => view.action("Use existing identity").props.onPress());
    assert.equal(view.input("Existing Ghost Kitchen private key").props.secureTextEntry, true);
    assert.equal(view.action("Create identity"), undefined);
    await act(() => view.input("Existing Ghost Kitchen private key").props.onChangeText("private fixture"));
    await act(() => view.action("Cancel import").props.onPress());
    assert.ok(view.action("Create identity"));
    await act(() => view.action("Use existing identity").props.onPress());
    assert.equal(view.action("Import identity").props.disabled, true);
    assert.deepEqual(view.clipboard, []);
    assert.ok(view.calls.every(call => call.name === "setup.status"));
  } finally { await view.unmount(); }
});

test("each identity failure shows its own coded message, apart from a failed request", async () => {
  let identityAnswer;
  const view = await mount(async (name) => {
    if (name === "setup.status") return status();
    if (name === "setup.identity") return identityAnswer();
    throw new Error(`unexpected ${name}`);
  });
  try {
    await act(() => view.action("Use existing identity").props.onPress());
    await act(() => view.input("Existing Ghost Kitchen private key").props.onChangeText("nsec1notakey"));
    identityAnswer = () => ({ saved: false, failure: { code: "invalid_key" } });
    await act(() => view.action("Import identity").props.onPress());
    await flush();
    assert.deepEqual(view.calls.findLast(({ name }) => name === "setup.identity").input, { privateKey: "nsec1notakey" });
    assert.equal(view.alerts().length, 1);
    assert.match(view.alerts()[0], /not a valid Ghost Kitchen private key.*\(code: invalid_key\)$/);
    // The key never stays in the form after an attempt: Import needs it typed again.
    assert.equal(view.action("Import identity").props.disabled, true);
    await act(() => view.action("Cancel import").props.onPress());
    assert.equal(view.action("Create identity").props.disabled, false);
    await act(() => view.action("Repair bundle location").props.onPress());
    assert.ok(view.action("Save bundle directory"), "the bundle folder can be fixed before an identity exists");

    identityAnswer = () => ({ saved: false, failure: { code: "storage", stage: "publish", errno: "EPERM" } });
    await act(() => view.action("Create identity").props.onPress());
    await flush();
    assert.deepEqual(view.calls.findLast(({ name }) => name === "setup.identity").input, {});
    assert.match(view.alerts()[0], /saving the key file.*\(code: storage\/publish\/EPERM\)$/);

    // A bundled CLI that cannot start to derive the public key says so.
    identityAnswer = () => ({ saved: false, failure: { code: "cli_start", cli: "cli_signal" } });
    await act(() => view.action("Create identity").props.onPress());
    await flush();
    assert.match(view.alerts()[0], /bundled Ghost Kitchen CLI, and that CLI did not start.*\(code: cli_start\/cli_signal\)$/);

    // A request that fails in transport is not reported as a key or storage problem.
    identityAnswer = () => { throw new Error("Request failed: socket closed requestType=plugin.rpc.invoke.request"); };
    await act(() => view.action("Create identity").props.onPress());
    await flush();
    assert.match(view.alerts()[0], /did not answer the identity request.*\(code: request\)$/);
    assert.ok(!view.text().includes("socket closed"));

    // An answer outside the allowlist fails the contract parse: a request failure too.
    identityAnswer = () => ({ saved: false, failure: { code: "storage", errno: "/Users/someone" } });
    await act(() => view.action("Create identity").props.onPress());
    await flush();
    assert.match(view.alerts()[0], /\(code: request\)$/);
    assert.ok(!view.text().includes("/Users/someone"));
  } finally { await view.unmount(); }
});

test("an unreadable saved identity and unreadable host settings each say why", async () => {
  let statusReads = 0;
  let view = await mount(async () => {
    statusReads++;
    return status({ identity: { source: "unavailable", failure: { code: "unsafe_directory" } } });
  });
  try {
    assert.match(view.alerts()[0], /^Cannot read your Ghost Kitchen identity\. .*~\/\.config\/buzz-paseo-setup .*folder check.*\(code: unsafe_directory\)$/);
    const beforeRetry = statusReads;
    await act(() => view.action("Try again").props.onPress());
    await flush();
    assert.ok(statusReads > beforeRetry, "Try again reloads status");
    // The bundle folder stays editable, so a wrong folder behind a CLI failure can be fixed here,
    // and a failed save says so on this screen.
    globalThis.__hostSettings.save = async () => false;
    await act(() => view.input("Replacement bundle directory").props.onChangeText("/elsewhere/buzz-setup"));
    await act(() => view.action("Save bundle directory").props.onPress());
    await flush();
    assert.ok(view.alerts().includes("Cannot save the bundle directory."), view.alerts().join(" | "));
  } finally { await view.unmount(); }

  view = await mount(async () => { throw new Error("Request failed: Ghost Kitchen Setup cannot read this host's saved connection settings. Reload Ghost Kitchen Setup in Settings, Plugins. (code: host_settings) requestType=plugin.rpc.invoke.request code=handler_error"); });
  try {
    assert.match(view.alerts()[0], /cannot read this host's saved connection settings.*\(code: host_settings\)/);
  } finally { await view.unmount(); }

  view = await mount(async () => { throw new Error("Request failed: socket closed"); });
  try {
    assert.deepEqual(view.alerts(), ["Cannot reach Ghost Kitchen Setup on this host. Retrying…"]);
  } finally { await view.unmount(); }
});

test("the access handoff copies only the public key and keeps retry available", async () => {
  const view = await mount(name => name === "setup.status"
    ? status({ identity: { source: "saved", pubkey: OWNER }, admission: "pending" }) : {});
  try {
    assert.match(view.text(), /Step 3 of 5/);
    await act(() => view.action("Copy owner public key").props.onPress());
    assert.deepEqual(view.clipboard, [OWNER]);
    assert.equal(view.action("Check Ghost Kitchen access").props.disabled, false);
    assert.equal(view.action("Run setup"), undefined);
  } finally { await view.unmount(); }
});

test("Check Ghost Kitchen access shows a CLI start failure apart from an unreachable relay", async () => {
  let accessAnswer;
  const view = await mount(async (name) => {
    if (name === "setup.status") return status({ identity: { source: "saved", pubkey: OWNER } });
    if (name === "setup.access") return accessAnswer();
    throw new Error(`unexpected ${name}`);
  });
  try {
    accessAnswer = () => { throw new Error("Request failed: Could not check access. The system stopped the bundled Ghost Kitchen CLI (SIGKILL) before it finished. On macOS, see Troubleshoot first run in the setup guide. (code: cli_signal) requestType=plugin.rpc.invoke.request code=handler_error"); };
    await act(() => view.action("Check Ghost Kitchen access").props.onPress());
    await flush();
    assert.deepEqual(view.alerts(), ["Could not check access. The system stopped the bundled Ghost Kitchen CLI (SIGKILL) before it finished. On macOS, see Troubleshoot first run in the setup guide. (code: cli_signal)"]);

    // An uncoded error is never shown raw.
    accessAnswer = () => { throw new Error("Request failed: ECONNRESET at /private/path"); };
    await act(() => view.action("Check Ghost Kitchen access").props.onPress());
    await flush();
    assert.deepEqual(view.alerts(), ["Cannot check Ghost Kitchen access. Check the CLI and relay connection, then retry."]);
  } finally { await view.unmount(); }
});

test("an enrolled hosted daemon offers its pairing QR code, drawn locally, and says when it is not ready", async () => {
  const qr = Array.from({ length: 21 }, (_, y) => (y % 2 ? "01" : "10").repeat(10) + "1");
  let gatewayState = "ready";
  const view = await mount(async (name) => {
    if (name === "setup.status") return status({
      identity: { source: "saved", pubkey: OWNER }, admission: "admitted", gatewayState,
      gateway: { pubkey: "d".repeat(64), admitted: gatewayState === "ready" },
    });
    if (name === "setup.pairing") return { link: "https://app.example/#connect=fixture", qr };
    if (name.startsWith("setup.")) return name === "setup.status" ? status() : { agents: [], truncated: false, channels: [], members: [], workspaces: [] };
    throw new Error(`unexpected ${name}`);
  });
  try {
    const rows = () => view.nodes().filter((node) => node.type === "View" && node.props.accessibilityRole === "image");
    assert.equal(rows().length, 0);
    assert.ok(view.action("Copy pairing link"));
    await act(() => view.action("Show pairing QR code").props.onPress());
    await flush();
    const [code] = rows();
    assert.match(code.props.accessibilityLabel, /Scan QR in the Paseo app/);
    // One row of views per QR row, each drawing runs of equal modules.
    assert.equal(code.children.length, 21);
    assert.equal(view.action("Hide pairing QR code").props.actionLabel, "Hide pairing QR code");
    await act(() => view.action("Hide pairing QR code").props.onPress());
    await flush();
    assert.equal(rows().length, 0);
  } finally { await view.unmount(); }
});

test("personal Settings shows the same workspace inbox without a local workspace", async () => {
  let checked = false;
  const request = { id: "e".repeat(64), name: "Demo studio", created_at: 1, expires_at: 2 };
  const view = await mount(async (name) => {
    if (name === "setup.status") return status({
      identity: { source: "saved", pubkey: OWNER }, admission: checked ? "admitted" : "unchecked",
      gatewayState: checked ? "ready" : "unchecked", workspaces: [],
    });
    if (name === "setup.access") { checked = true; return { admission: "admitted" }; }
    if (name === "setup.workspace-requests.list") return { requests: [request], truncated: false, pending: null };
    if (name === "setup.workspace-requests.review") return {
      name: request.name, channel: null, channelName: "demo-studio", allowNoTeammate: true, people: [],
    };
    throw new Error(`unexpected ${name}`);
  });
  try {
    assert.ok(view.action("Open inbox"));
    assert.ok(!view.calls.some(({ name }) => name === "setup.workspace-requests.list"));
    await act(() => view.action("Open inbox").props.onPress());
    await flush();
    assert.ok(checked);
    await act(() => view.action("Review Demo studio").props.onPress());
    await flush();
    assert.ok(view.action("Approve workspace"));
    const visibility = view.nodes().find(node => node.type === "SettingsRow" && node.props.label === "Workspace visibility");
    assert.match(visibility.props.hint, /Only channel members can read private channel content/);
  } finally { await view.unmount(); }
});

test("the inbox review shows the hosted agent choice and approves only the agents left on", async () => {
  let checked = false;
  const [frigg, tyr] = ["1".repeat(64), "2".repeat(64)];
  const request = { id: "e".repeat(64), name: "Launch", agents: [frigg, tyr] };
  const view = await mount(async (name) => {
    if (name === "setup.status") return status({
      identity: { source: "saved", pubkey: OWNER }, admission: checked ? "admitted" : "unchecked",
      gatewayState: checked ? "ready" : "unchecked", workspaces: [],
    });
    if (name === "setup.access") { checked = true; return { admission: "admitted" }; }
    if (name === "setup.workspace-requests.list") return { requests: [request], truncated: false, pending: null };
    if (name === "setup.workspace-requests.review") return {
      name: request.name, channel: null, channelName: "launch", allowNoTeammate: true, people: [],
      requested: [{ pubkey: frigg, name: "Frigg", yours: true }, { pubkey: tyr, name: "Tyr", yours: true }],
      notRequested: ["Baldr"],
    };
    if (name === "setup.workspace-requests.approve") return { accepted: true };
    throw new Error(`unexpected ${name}`);
  });
  try {
    await act(() => view.action("Open inbox").props.onPress());
    await flush();
    await act(() => view.action("Review Launch").props.onPress());
    await flush();
    const row = (label) => view.nodes().find((node) => node.type === "SettingsRow" && node.props.label === label);
    const toggles = () => view.nodes().filter((node) => node.type === "SettingsSwitch");
    assert.deepEqual(toggles().map(({ props }) => [props.label, props.value]), [["Frigg", true], ["Tyr", true]]);
    assert.match(row("Who joins").props.hint, /Frigg, your agent\nTyr, your agent$/);
    await act(() => toggles().find(({ props }) => props.label === "Tyr").props.onValueChange(false));
    assert.doesNotMatch(row("Who joins").props.hint, /Tyr/);
    assert.equal(row("Not joining").props.hint, "Tyr, Baldr");
    await act(() => view.action("Approve workspace").props.onPress());
    await flush();
    const sent = view.calls.find(({ name }) => name === "setup.workspace-requests.approve");
    assert.deepEqual(sent.input.agents, [frigg], "only the agents left on are approved");
  } finally { await view.unmount(); }
});

test("maintenance copies only the pinned installer for a fresh compatible release", async t => {
  let reply;
  let now = Date.now();
  t.mock.method(Date, "now", () => now);
  const revision = "b".repeat(40);
  const tag = "buzz-cli-bbbbbbbbbbbb";
  const available = { status: "available", tag, revision };
  const view = await mount(async name => {
    if (name === "setup.status") return status({ identity: { source: "saved", pubkey: OWNER } });
    if (name === "setup.bundle.check") return reply();
    throw new Error(`unexpected ${name}`);
  });
  const row = text => view.nodes().find(node => node.type === "SettingsRow" && node.props.label.startsWith(text));
  const press = label => act(() => view.action(label).props.onPress());
  const check = next => { reply = () => next; return press("Check for updates"); };
  const noCopy = count => {
    assert.equal(view.action("Copy installer command"), undefined);
    assert.equal(view.clipboard.length, count);
  };
  try {
    await press("Open maintenance");
    assert.match(view.action("Check for updates").props.label, /Installed version: buzz-cli-aaaaaaaaaaaa/);
    await press("Update Ghost Kitchen Setup");
    noCopy(0);
    await check({ status: "incompatible", tag });
    assert.ok(row("Available release:"));
    noCopy(0);
    reply = () => { throw new Error("lookup failure"); };
    await press("Check for updates");
    assert.ok(row("Could not verify a private release."));
    noCopy(0);
    await check({ status: "available", tag });
    noCopy(0);
    await check({ ...available, revision: "c".repeat(40) });
    noCopy(0);

    await check(available);
    assert.ok(row(`Compatible update: ${tag}`));
    await press("Copy installer command");
    assert.deepEqual(view.clipboard, [
      `bash -o pipefail -c 'gh api --hostname github.com -H "Accept: application/vnd.github.raw" "repos/voltagecloud/ghost-kitchen/contents/voltage/paseo-setup/install.sh?ref=${revision}" | GH_HOST=github.com BUZZ_SETUP_REPO=voltagecloud/ghost-kitchen bash -s -- "$@"' bash --tag ${tag} --revision ${revision}`,
    ]);
    assert.match(row("If installation fails").props.label, /attempts to restore.*follow the terminal’s backup and reload instructions/);

    let finish;
    const priorCopy = view.action("Copy installer command").props.onPress;
    reply = () => new Promise(resolve => { finish = resolve; });
    await act(() => { void view.action("Check for updates").props.onPress(); });
    assert.equal(view.action("Checking…").props.disabled, true);
    await act(() => priorCopy());
    noCopy(1);
    await act(() => finish(available));
    now += 5 * 60_000;
    await press("Copy installer command");
    assert.ok(row("The release check expired."));
    noCopy(1);
  } finally { await view.unmount(); }
});

test("personal setup guides first chat, returning users and enrollment recovery", async () => {
  const channel = "11111111-1111-4111-8111-111111111111";
  const channels = [{ channel_id: channel, name: "example" }];
  const workspaces = [{ channel, slug: "example", directory: "example" }];
  const base = { identity: { source: "saved", pubkey: OWNER }, admission: "admitted",
    gatewayState: "ready", gateway: { pubkey: "d".repeat(64), admitted: true } };
  for (const [patch, next, action] of [
    [{}, /deploy a starter team or ask to join a channel/, "Manage channels and agents"],
    [{ channels }, /prepare a workspace on a channel/, "Manage workspaces"],
    [{ channels, workspaces }, /prepare a workspace to check access/, "Manage workspaces"],
    [{ channels, workspaces, readyWorkspace: { ...workspaces[0], shared: false } }, /open your workspace to start a chat/, "Manage workspaces"],
    [{ gatewayState: "pending", gateway: { ...base.gateway, admitted: false } }, /renew enrollment/, "Open maintenance"],
    [{ gatewayState: "unavailable", gateway: null }, /Refresh Ghost Kitchen access/, "Refresh Ghost Kitchen access and channels"],
  ]) {
    const view = await mount(name => name === "setup.status" ? status({ ...base, ...patch }) : {});
    try {
      assert.match(view.nodes().find(node => node.type === "SettingsRow" || node.type === "SettingsAction").props.label, next);
      if (patch.readyWorkspace) assert.doesNotMatch(view.text(), /Step \d of 5/);
      else if (patch.gatewayState) assert.match(view.text(), /Step 4 of 5/);
      else assert.match(view.text(), /Step 5 of 5/);
      assert.ok(view.action(action));
      if (patch.channels) {
        if (!patch.readyWorkspace) assert.ok(view.nodes().some(node => node.props.hint?.includes("add or import an agent")));
        await act(() => view.action("Manage channels and agents").props.onPress());
        const labels = view.nodes().map(node => node.props.label);
        const disclosure = labels.findIndex(label => label?.includes("Channel members can read"));
        assert.ok(disclosure >= 0 && disclosure < labels.indexOf("Share the team in the channels it joins"));
      }
      assert.equal(view.action("Run setup"), undefined);
    } finally { await view.unmount(); }
  }
});

test("saving a hosted agent order replaces the automatic preview without reopening Setup", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let failedPoll = false;
  const agent = "d1".repeat(32), id = "wa_" + "b".repeat(26);
  const account = { id, provider: "claude", alias: "Studio", org: null, status: "ready" };
  const store = { enabled: true, revision: "4", accounts: [account] };
  const worker = { agent, name: "Scout", accounts: [id] };
  const list = { agent, revision: "1", routes: [], pins: [], pins_truncated: false };
  let custom = false, enabled = false, revoked = false, cleared = false;
  const view = await mount((name, input) => {
    if (name === "setup.status" && failedPoll) throw new Error("Temporary failure");
    if (name === "setup.status") return status({ hosted: true });
    if (name === "setup.work-accounts.list") return enabled ? { ...store, accounts: revoked ? [{ ...account, status: "revoked" }] : [account] } : { enabled, revision: "", accounts: [] };
    if (name === "setup.work-accounts.roster") return { ...store, workers: [worker], workers_truncated: false, marks_unavailable: false };
    if (name === "setup.work-accounts.show") return cleared ? { ...list, revision: "3" } : list;
    if (name === "setup.work-accounts.assign") {
      custom = true;
      return { ...list, revision: "2", routes: input.routes };
    }
    if (name === "setup.work-accounts.set-mode") {
      custom = false;
      cleared = true;
      return { worker: { ...worker, revision: "3", setting: "auto", uses: "auto", provider: "claude", review: false } };
    }
    if (name === "setup.work-accounts.routing" && !enabled) throw new Error("Preview unavailable");
    if (name === "setup.work-accounts.routing") return {
      default: "auto", default_revision: "", workers_truncated: false,
      workers: [{ ...worker, revision: custom ? "2" : "1", setting: custom ? "custom" : "default",
        uses: custom ? "custom" : "auto", provider: "claude", review: false }],
    };
    return {};
  });
  try {
    const field = label => view.nodes().find(node => node.props.label === label);
    assert.equal(view.action("Add account"), undefined);
    enabled = true;
    await act(() => view.action("Refresh routing").props.onPress());
    await flush();
    assert.ok(view.action("Add account"));
    assert.ok(field("Scout: all ready Claude Code accounts: Studio"));
    await act(() => view.action("Edit routing").props.onPress());
    const defaultLabel = "Default for agents without their own setting";
    await act(() => field(defaultLabel).props.onValueChange("off"));
    await act(() => field("Agent").props.onValueChange(agent));
    await act(() => field("Add to this list").props.onValueChange(id));
    await act(() => view.input("Model for entry 1").props.onChangeText("draft-model"));
    failedPoll = true;
    await act(async () => t.mock.timers.tick(1500));
    assert.ok(view.alerts().length);
    assert.equal(view.action("Save account list").props.disabled, true);
    failedPoll = false;
    await act(async () => t.mock.timers.tick(1500));
    assert.equal(view.action("Save account list").props.disabled, false);
    enabled = false;
    await act(() => view.action("Refresh accounts").props.onPress());
    assert.equal(view.action("Save account list"), undefined);
    enabled = true;
    revoked = true;
    await act(() => view.action("Refresh routing").props.onPress());
    assert.equal(field("Agent").props.value, agent);
    assert.equal(view.input("Model for entry 1").props.initialValue, "draft-model");
    assert.equal(view.action("Save account list").props.disabled, true);
    await act(() => view.action("Save account list").props.onPress());
    assert.equal(custom, false);
    revoked = false;
    await act(() => view.action("Refresh accounts").props.onPress());
    await act(() => view.action("Save account list").props.onPress());
    assert.deepEqual(view.calls.find(call => call.name === "setup.work-accounts.assign").input.routes,
      [{ account: id, provider: "claude", model: "draft-model" }]);
    await flush();
    assert.equal(field("Scout: all ready Claude Code accounts: Studio"), undefined);
    assert.ok(field("Scout: custom order: Studio"));
    const saved = "Saved order · Claude Code · Studio (Ready)";
    assert.ok(field(saved));
    revoked = true;
    await act(() => view.action("Refresh accounts").props.onPress());
    assert.ok(field("Saved order · Claude Code · Studio (Revoked)"));
    revoked = false;
    await act(() => view.action("Refresh routing").props.onPress());
    assert.ok(field(saved));
    assert.equal(field(defaultLabel).props.value, "off");
    await act(() => view.action("Edit Scout").props.onPress());
    await act(() => field("Routing for Scout").props.onValueChange("auto"));
    await act(() => view.action("Apply to Scout").props.onPress());
    await flush();
    assert.equal(field(saved), undefined);
    assert.ok(view.nodes().some(node => node.props.label?.startsWith("No saved order.")));
    assert.ok(field("Scout: all ready Claude Code accounts: Studio"));
    assert.equal(view.calls.filter(call => call.name === "setup.work-accounts.show").length, 2);
  } finally { await view.unmount(); }
});

test("a gateway or owner change isolates the account list from late responses", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let gateway = "d".repeat(64), owner = OWNER, finish;
  const old = new Promise(resolve => { finish = resolve; });
  const list = alias => ({ enabled: true, revision: "1", accounts: [
    { id: "wa_" + "a".repeat(26), provider: "claude", status: "ready", alias, org: null },
  ] });
  const view = await mount(name => {
    if (name === "setup.status") return status({ hosted: true, identity: { source: "saved", pubkey: owner },
      gateway: { pubkey: gateway, admitted: true }, gatewayState: "ready" });
    if (name === "setup.work-accounts.list") return gateway.startsWith("d") ? old : list(owner === OWNER ? "Current" : "Other");
    return {};
  });
  const ready = alias => view.nodes().some(node => node.props.label === "Ready · " + alias);
  try {
    // Hosted Setup is organized into the 4 clean sections without copy-profiles noise.
    const sections = view.nodes().filter(n => n.type === "SettingsSection").map(n => n.props.title);
    assert.ok(sections.includes("Credentials & identity"));
    assert.ok(sections.includes("Workspaces"));
    assert.ok(!sections.includes("Register your Paseo profiles as Ghost Kitchen agents"));
    assert.equal(view.action("Copy profiles for Ghost Kitchen"), undefined);
    assert.ok(view.nodes().some(node => node.props.hint?.includes("Channel members can read")));
    gateway = "e".repeat(64);
    await act(async () => t.mock.timers.tick(1500));
    assert.ok(ready("Current"));
    await act(async () => finish(list("Old")));
    assert.ok(ready("Current") && !ready("Old"));
    owner = "f".repeat(64);
    await act(async () => t.mock.timers.tick(1500));
    assert.ok(ready("Other") && !ready("Current"));
  } finally { await view.unmount(); }
});

test("a delayed save refreshes only the original session and keeps the selected agent’s draft", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const scout = "d1".repeat(32), beta = "d2".repeat(32), id = "wa_" + "b".repeat(26);
  const store = { enabled: true, revision: "4", accounts: [{ id, provider: "claude", alias: "Studio", org: null, status: "ready" }] };
  const workers = [{ agent: scout, name: "Scout", accounts: [id] }, { agent: beta, name: "Beta", accounts: [] }];
  for (const outcome of ["success", "rejected", "replaced"]) {
    const pending = Promise.withResolvers();
    let targetRevision = "a", saved = false;
    const view = await mount(async (name, input) => {
      if (name === "setup.status") return status({ hosted: true, targetRevision });
      if (name === "setup.work-accounts.list") return store;
      if (name === "setup.work-accounts.roster") return { ...store, workers, workers_truncated: false, marks_unavailable: false };
      const list = { agent: input.agent, revision: "1", routes: [], pins: [], pins_truncated: false };
      if (name === "setup.work-accounts.show") return list;
      if (name === "setup.work-accounts.assign") {
        await pending.promise;
        saved = true;
        return { ...list, revision: "2", routes: input.routes };
      }
      if (name === "setup.work-accounts.routing") return {
        default: "auto", default_revision: "", workers_truncated: false,
        workers: [{ ...workers[0], revision: "1", setting: saved ? "custom" : "default",
          uses: saved ? "custom" : "auto", provider: "claude", review: false }],
      };
      return {};
    });
    try {
      const field = label => view.nodes().find(node => node.props.label === label);
      const select = async agent => {
        await act(() => field("Agent").props.onValueChange(agent));
        await act(() => field("Add to this list").props.onValueChange(id));
      };
      await select(scout);
      await act(() => view.action("Save account list").props.onPress());
      await select(beta);
      await act(() => view.input("Model for entry 1").props.onChangeText("beta-draft"));
      if (outcome === "replaced") {
        targetRevision = "b";
        await act(async () => t.mock.timers.tick(1500));
      }
      const previews = () => view.calls.filter(call => call.name === "setup.work-accounts.routing").length;
      const before = previews();
      if (outcome === "rejected") pending.reject(new Error("Save refused"));
      else pending.resolve();
      await flush();
      assert.equal(previews() - before, outcome === "success" ? 1 : 0);
      if (outcome === "success") assert.ok(field("Scout: custom order: Studio"));
      if (outcome !== "replaced") {
        assert.equal(field("Agent").props.value, beta);
        await act(() => view.action("Save account list").props.onPress());
        const last = view.calls.findLast(call => call.name === "setup.work-accounts.assign");
        assert.equal(last.input.agent, beta);
        assert.equal(last.input.routes[0].model, "beta-draft");
      }
    } finally { await view.unmount(); }
  }
});

test("an invited owner approves the default team inline and exclusions stay under Advanced", async () => {
  const agents = ["b", "c"].map(name => ({ name, pubkey: name.repeat(64) }));
  const approvals = [];
  const view = await mount((name, input) => {
    if (name === "setup.status") return status({ identity: { source: "saved", pubkey: OWNER }, admission: "admitted" });
    if (name === "setup.invited-teams") return [{ channel: "11111111-1111-4111-8111-111111111111",
      name: "Studio", revision: "one", retry: false, uncertain: false, agents }];
    if (name === "setup.approve-team") {
      approvals.push(input);
      return { confirmed: 1, remaining: 0, uncertain: false };
    }
    return {};
  });
  try {
    assert.equal(approvals.length, 0);
    const advanced = view.nodes().find(n => n.props.label === "Agents joining (2)");
    assert.equal(advanced.props.actionLabel, "Advanced");
    await act(() => advanced.props.onPress());
    await act(() => view.nodes().find(n => n.props.hint === agents[0].pubkey).props.onValueChange(false));
    await act(() => view.action("Approve team").props.onPress());
    assert.deepEqual(approvals.map(input => input.agents), [[agents[1].pubkey]]);
  } finally { await view.unmount(); }
});

test("the same missing membership can be retried after consecutive refusals", async () => {
  const agent = { name: "Scout", pubkey: "e".repeat(64) };
  let attempts = 0;
  const view = await mount((name) => {
    if (name === "setup.status") return status({ identity: { source: "saved", pubkey: OWNER }, admission: "admitted" });
    if (name === "setup.invited-teams") return [{ channel: "11111111-1111-4111-8111-111111111111",
      name: "Studio", revision: "same", retry: true, uncertain: false, agents: [agent] }];
    if (name === "setup.approve-team") {
      attempts++;
      return { confirmed: 0, remaining: 1, uncertain: false };
    }
    return {};
  });
  try {
    for (let i = 0; i < 2; i++) {
      await act(() => view.action("Retry").props.onPress());
      await act(() => view.action("Check again").props.onPress());
      await flush();
    }
    assert.equal(attempts, 2);
  } finally { await view.unmount(); }
});

test("personal sidebar inbox offers the full private team without opening setup", async () => {
  const agents = ["b", "c"].map(name => ({ name, pubkey: name.repeat(64) }));
  const approvals = [];
  const view = await mount((name, input) => {
    if (name === "setup.status") return status({ identity: { source: "saved", pubkey: OWNER },
      admission: "admitted", gatewayState: "ready" });
    if (name === "setup.workspace-requests.list") return { requests: [], truncated: false, pending: null };
    if (name === "setup.invited-teams") return [{ channel: "11111111-1111-4111-8111-111111111111",
      name: "Studio", revision: "one", retry: false, uncertain: false, agents }];
    if (name === "setup.approve-team") {
      approvals.push(input);
      return { confirmed: 2, remaining: 0, uncertain: false };
    }
    throw new Error(name);
  }, {}, WorkspaceRequestInbox);
  try {
    assert.equal(approvals.length, 0);
    assert.equal(view.action("Advanced").props.label, "Agents joining (2)");
    assert.equal(view.action("Exclude all"), undefined);
    await act(() => view.action("Approve team").props.onPress());
    assert.deepEqual(approvals.map(input => input.agents), [agents.map(agent => agent.pubkey)]);
  } finally { await view.unmount(); }
});

test("unconfirmed invitations stay visible while Retry sends only the refused membership", async () => {
  const unknown = "a".repeat(64);
  const safe = { name: "Scout", pubkey: "e".repeat(64) };
  const writes = [];
  const view = await mount((name, input) => {
    if (name === "setup.status") return status({ identity: { source: "saved", pubkey: OWNER }, admission: "admitted" });
    if (name === "setup.invited-teams") return [{ channel: "11111111-1111-4111-8111-111111111111",
      name: "Studio", revision: "mixed", retry: true, uncertain: true, unconfirmed: [unknown], agents: [safe] }];
    if (name === "setup.approve-team") {
      writes.push(input.agents);
      return { confirmed: 1, remaining: 0, uncertain: true };
    }
    return {};
  });
  try {
    assert.ok(view.nodes().some(n => n.props.hint === unknown));
    await act(() => view.action("Retry").props.onPress());
    assert.deepEqual(writes, [[safe.pubkey]]);
  } finally { await view.unmount(); }
});

test("pending personal enrollment: the expired-grant guidance names controls that exist, in order", async () => {
  const view = await mount(name => name === "setup.status"
    ? status({ identity: { source: "saved", pubkey: OWNER }, admission: "admitted", gatewayState: "pending",
        gateway: { pubkey: "d".repeat(64), admitted: false, permissions: ["channel-create"] } })
    : {});
  try {
    const titles = () => view.nodes().filter(n => n.type === "SettingsSection").map(n => n.props.title);
    // Step 1 of the guidance: Hosted daemon. Credentials & API keys does not exist yet.
    assert.ok(titles().includes("Hosted daemon"), titles().join("|"));
    assert.ok(!titles().includes("Credentials & API keys"));
    // Step 2: Edit enrollment and credentials.
    await act(() => view.action("Edit enrollment and credentials").props.onPress());
    // Step 3: Run setup.
    assert.ok(view.action("Run setup"), "Run setup is reachable on the pending personal host");
    assert.equal(view.action("Save credential changes"), undefined);
  } finally { await view.unmount(); }
});

test("Day-1 enrollment hides premature Day-2 tools; enrolled personal host promotes Credentials & API keys and auto-refreshes routing on account changes", async () => {
  const id = "wa_" + "a".repeat(26);
  const agent = "d1".repeat(32);
  let revoked = false;
  let routingReads = 0;
  // Before enrollment completes, Day-2 sections stay hidden so Step 4 stays focused.
  const pre = await mount(name => name === "setup.status"
    ? status({ identity: { source: "saved", pubkey: OWNER }, admission: "admitted", gatewayState: "absent", gateway: null })
    : {});
  try {
    assert.equal(pre.action("Manage workspaces"), undefined);
    assert.equal(pre.action("Manage channels and agents"), undefined);
    assert.ok(pre.action("Run setup"));
  } finally { await pre.unmount(); }

  // After enrollment is ready, Credentials & API keys sits at top level (outside Maintenance)
  // and revoking an account refreshes Automatic routing automatically.
  const view = await mount(name => {
    if (name === "setup.status") return status({
      identity: { source: "saved", pubkey: OWNER }, admission: "admitted",
      gatewayState: "ready", gateway: { pubkey: "d".repeat(64), admitted: true, permissions: ["channel-create"] },
      profile: { stored: true, github_login: "ada", git_name: "Ada", git_email: "ada@example.test",
        github_token: true, git_signing_key: true, via_profile: true, op_token: true, codex_login: null, models: [] },
    });
    if (name === "setup.work-accounts.list") return {
      enabled: true, revision: revoked ? "5" : "4",
      accounts: [{ id, provider: "claude", alias: "Studio", org: null, status: revoked ? "revoked" : "ready" }],
    };
    if (name === "setup.work-accounts.revoke") {
      revoked = true;
      return { enabled: true, revision: "5", accounts: [{ id, provider: "claude", alias: "Studio", org: null, status: "revoked" }] };
    }
    if (name === "setup.work-accounts.routing") {
      routingReads++;
      return {
        default: "auto", default_revision: "", workers_truncated: false,
        workers: [{ agent, name: "Scout", revision: "1", setting: "default",
          uses: revoked ? "developer" : "auto", provider: "claude", accounts: revoked ? [] : [id], review: false }],
      };
    }
    return {};
  });
  try {
    // Top-level Credentials & API keys works without opening Maintenance.
    assert.ok(view.action("Edit enrollment and credentials"));
    await act(() => view.action("Edit enrollment and credentials").props.onPress());
    assert.ok(view.action("Save credential changes"));
    assert.equal(view.action("Run setup"), undefined);
    assert.ok(view.action("Edit API keys & model credentials"));
    await act(() => view.action("Edit API keys & model credentials").props.onPress());
    assert.ok(view.nodes().some(n => /Developer profile fallback.*Automatic routing.*Accounts section on this page/.test(n.props.label ?? "")));
    assert.ok(view.action("Review permissions"));
    // Revoking an account automatically refreshes Automatic routing.
    const readsBeforeRevoke = routingReads;
    await act(() => view.action("Manage Studio").props.onPress());
    await act(() => view.action("Revoke Studio").props.onPress());
    await act(() => view.action("Confirm revoke Studio").props.onPress());
    await flush();
    assert.ok(routingReads > readsBeforeRevoke, "Automatic routing refreshed after account revoke");
    assert.ok(view.nodes().some(n => /Scout: developer profile/.test(n.props.label ?? "")));
  } finally { await view.unmount(); }
});

test("the first-chat step reads confirmed state only and never infers readiness from enrollment", () => {
  const base = { approved: true, enrolled: true, gatewayState: "ready", gatewayAdmitted: true, catalogError: false,
    channelCount: 1, agentCount: 1, hasWorkspaceOnVisibleChannel: false, workspaceReady: false };
  assert.equal(firstChatStep({ ...base, approved: false }), null);
  assert.equal(firstChatStep({ ...base, enrolled: false }), null);
  assert.equal(firstChatStep({ ...base, gatewayState: "pending" }), null);
  const unknown = firstChatStep({ ...base, gatewayState: "unavailable" });
  assert.match(unknown.label, /unavailable/);
  assert.doesNotMatch(unknown.label, /no channel|get a channel/i);
  assert.equal(firstChatStep({ ...base, catalogError: true }).action.open, "access");
  assert.equal(firstChatStep({ ...base, channelCount: 0 }).action.open, "people");
  assert.equal(firstChatStep({ ...base }).action.open, "workspaces");
  assert.match(firstChatStep({ ...base, agentCount: 0 }).hint, /add or import an agent/);
  const ready = firstChatStep({ ...base, workspaceReady: true });
  assert.match(ready.label, /open your workspace/i);
  assert.equal(ready.action, undefined);
});

test("the enrolled host offers one actionable first-chat step that opens the existing tool", async () => {
  const channel = "11111111-1111-4111-8111-111111111111";
  const channels = [{ channel_id: channel, name: "example" }];
  const view = await mount(name => name === "setup.status" ? status({ identity: { source: "saved", pubkey: OWNER },
    admission: "admitted", gatewayState: "ready", gateway: { pubkey: "d".repeat(64), admitted: true }, channels }) : {});
  try {
    assert.equal(view.nodes().some(node => node.type === "SettingsSection" && node.props.title === "Prepare a workspace"), false);
    await act(() => view.action("Prepare a workspace").props.onPress());
    assert.ok(view.nodes().some(node => node.type === "SettingsSection" && node.props.title === "Prepare a workspace"));
    assert.ok(view.action("Hide workspace tools"));
  } finally { await view.unmount(); }
});

test("an unavailable gateway read is called unknown with a refresh path, not an empty setup", async () => {
  const view = await mount(name => name === "setup.status" ? status({ identity: { source: "saved", pubkey: OWNER },
    admission: "admitted", gatewayState: "unavailable", gateway: null }) : {});
  try {
    assert.doesNotMatch(view.text(), /Manage workspaces to prepare|get a channel/);
    assert.ok(view.action("Refresh Ghost Kitchen access and channels"));
    assert.equal(view.action("Prepare a workspace"), undefined);
  } finally { await view.unmount(); }
});

test("hosted Work accounts points to the Accounts section instead of rendering nothing", async () => {
  const hosted = await mount(name => name === "work-accounts.list" ? { local: false, routes: [] } : {}, {}, WorkAccounts);
  try {
    const labels = hosted.nodes().map(node => [node.props.label, node.props.hint].filter(Boolean).join(" ")).join("\n");
    assert.match(labels, /hosted daemon/);
    assert.match(labels, /Accounts section/);
    assert.equal(hosted.action("Prepare sign-in"), undefined);
  } finally { await hosted.unmount(); }
  const failed = await mount(name => { if (name === "work-accounts.list") throw new Error("rpc 500 secret-detail"); return {}; }, {}, WorkAccounts);
  try {
    const labels = failed.nodes().map(node => [node.props.label, node.props.hint, node.props.error].filter(Boolean).join(" ")).join("\n");
    assert.match(labels, /unknown, not empty/);
    assert.doesNotMatch(labels, /secret-detail|rpc 500/);
    assert.ok(failed.action("Retry"));
  } finally { await failed.unmount(); }
});
