import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

// Disposable-fixture journey in a real browser, on a desktop and a phone viewport:
//   1. a brand-new owner: Create identity -> Check Ghost Kitchen access -> Run setup -> pairing,
//      then Ghost Kitchen status from zero channels to Ready;
//   2. a returning owner whose hosted People in channels shows Missing permission: the owner
//      opens Manage channels and agents, uses Review permissions, saves, and hosted Refresh recovers.
// The REAL Ghost Kitchen Setup (client/setup.tsx), Agents, Agents in channels and People in
// channels are bundled; only the host UI primitives (plain React DOM) and the rpc are fixtures.
// Nothing is delivered: the "hosted reply" is a labelled placeholder this harness draws after the
// hosted roster loads. Nothing here proves a real relay, daemon, provider or agent reply.
//
// Needs a browser. Set PASEO_PHONE_PLAYWRIGHT to an installed playwright-core (with
// chromium-headless-shell); otherwise it skips. The prefix needs react-dom.
// Set PASEO_JOURNEY_EVIDENCE to a directory to write sanitized evidence (JSON + screenshots).
const prefix = process.env.PASEO_TEST_PREFIX;
const playwrightPath = process.env.PASEO_PHONE_PLAYWRIGHT;
const evidenceDir = process.env.PASEO_JOURNEY_EVIDENCE;
const skip = !playwrightPath && "Set PASEO_PHONE_PLAYWRIGHT to a playwright-core install to run the journey check";
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");

const VIEWPORTS = { phone: { width: 390, height: 844 }, desktop: { width: 1280, height: 800 } };
const root = await mkdtemp(join(tmpdir(), "buzz-setup-journey-"));
after(() => rm(root, { recursive: true, force: true }));
const here = (path) => fileURLToPath(new URL(path, import.meta.url));
const require = createRequire(join(prefix, "package.json"));

const OWNER = "a1".repeat(32), GATEWAY = "d".repeat(64), SCOUT = "1".repeat(64), ALICE = "a".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";

const hostUi = `import React from "react";
const Text = ({ label, hint, error }) => <div className="text"><div>{label}</div>{hint && <div className="hint">{hint}</div>}{error && <div className="error">{error}</div>}</div>;
export const SettingsSwitch = ({ label, value, onValueChange, disabled, ...props }) => <label className="row"><Text label={label} {...props} /><input type="checkbox" aria-label={label} checked={!!value} disabled={disabled} onChange={event => onValueChange(event.target.checked)} /></label>;
export const TextInput = ({ accessibilityLabel, value, onChangeText, editable }) => <textarea aria-label={accessibilityLabel} value={value} disabled={editable === false} onChange={event => onChangeText(event.target.value)} />;
export const SettingsSection = ({ title, children }) => <section><h2>{title}</h2>{children}</section>;
export const SettingsCard = ({ children }) => <div className="card">{children}</div>;
export const SettingsRow = ({ children, ...props }) => <div className="row"><Text {...props} />{children}</div>;
export const SettingsAction = ({ actionLabel, onPress, disabled, ...props }) => <div className="row"><Text {...props} /><button disabled={disabled} onClick={onPress}>{actionLabel}</button></div>;
export const SettingsSelect = ({ value, options, onValueChange, disabled, ...props }) => <div className="row"><Text {...props} /><select aria-label={props.label} value={value} disabled={disabled} onChange={event => onValueChange(event.target.value)}>{options.map(option => <option key={option.value} value={option.value}>{option.label}</option>)}</select></div>;
export const SettingsInput = ({ initialValue, onChangeText, placeholder, disabled, secureTextEntry, ...props }) => <div className="row"><Text {...props} /><input aria-label={props.label} type={secureTextEntry ? "password" : "text"} defaultValue={initialValue} placeholder={placeholder} disabled={disabled} onChange={event => onChangeText(event.target.value)} /></div>;
export const copyText = async (text) => { (window.__copied ??= []).push("copied"); };
export const openExternalUrl = () => {};
export const View = ({ children }) => <div>{children}</div>;
export const Pressable = ({ children, onPress, accessibilityLabel }) => <button aria-label={accessibilityLabel} onClick={onPress}>{children}</button>;
export const NativeText = ({ children, accessibilityRole }) => <p role={accessibilityRole}>{children}</p>;
`;

const entry = `
import { createRoot } from "react-dom/client";
import { BuzzSetup } from ${JSON.stringify(here("./client/setup.tsx"))};
import { ChannelMembers } from ${JSON.stringify(here("./client/channel-members.tsx"))};
let root;
globalThis.mountView = (name) => {
  root?.unmount();
  root = createRoot(document.getElementById("app"));
  root.render(name === "hosted" ? <ChannelMembers hosted targetRevision="t1" disabled={false} job={null} /> : <BuzzSetup theme={{ colors: { foreground: "#111", foregroundMuted: "#555" } }} />);
};
`;

// The disposable relay, daemon and Sandbox manager: one state object, driven by the rpc below.
const fixtureSource = `
const F = globalThis.__F = {
  calls: [], copied: [], granted: [], jobSerial: 0,
  identity: null, admission: "unchecked", gateway: null, gatewayState: "absent", profile: null,
  catalogError: false, channels: [], agents: [], workspaces: [], readyWorkspace: null, job: null, credentialSetup: null,
  starts: [], invitations: [],
};
const status = () => ({
  configured: true, loginAvailable: false, loginReady: false, loginId: null, loginRunning: false,
  connection: { relay: "wss://relay.example", manager: "c".repeat(64) }, targetRevision: "rev-" + F.jobSerial,
  identity: F.identity, admission: F.admission, channels: structuredClone(F.channels), workspaces: structuredClone(F.workspaces),
  agents: structuredClone(F.agents), gateway: F.gateway ? { pubkey: F.gateway.pubkey, admitted: F.gateway.admitted, permissions: F.gateway.permissions } : null,
  gatewayState: F.gatewayState, readyWorkspace: F.readyWorkspace, profile: F.profile, job: F.job, credentialSetup: F.credentialSetup,
  catalogError: F.catalogError, signingKey: null,
});
const roster = () => ({
  owner: ${JSON.stringify(OWNER)}, acting_as: "gateway", permissions: F.granted, community_known: true, guest_assignment: false, warnings: [],
  channels: [{ channel_id: ${JSON.stringify(TEAM)}, name: "team", type: "stream", private: true, role: "admin", archived: false, agent_allowlists: null, members: [
    { pubkey: ${JSON.stringify(OWNER)}, role: "admin" }, { pubkey: ${JSON.stringify(ALICE)}, role: "member" }, { pubkey: ${JSON.stringify(SCOUT)}, role: "member" } ], shared_agents: [${JSON.stringify(SCOUT)}] }],
  identities: [
    { pubkey: ${JSON.stringify(OWNER)}, class: "self", name: "Taylor", community: true },
    { pubkey: ${JSON.stringify(ALICE)}, class: "person", name: "Alice", community: true },
    { pubkey: ${JSON.stringify(SCOUT)}, class: "own_agent", name: "Scout", owner: ${JSON.stringify(OWNER)} } ],
});
const membership = () => ({ owner: ${JSON.stringify(OWNER)}, channels: F.channels.map(c => ({ ...c, type: "stream", solo: true })), agents: F.agents.map(a => ({ ...a, channels: 1 })), pairs: [], warnings: [], excluded_agents: [], archived_channels: [] });
const handlers = {
  "setup.status": () => status(),
  "setup.identity": () => { F.identity = { source: "saved", pubkey: ${JSON.stringify(OWNER)} }; return { saved: true }; },
  "setup.access": () => { if (F.admission === "unchecked") F.admission = "admitted"; F.catalogError = false; return { admission: F.admission }; },
  "setup.start": (input) => {
    F.starts.push(JSON.parse(JSON.stringify(input)));
    const id = "00000000-0000-4000-8000-" + String(F.starts.length).padStart(12, "0");
    F.jobSerial += 2;
    F.credentialSetup = { id, phase: "running" };
    F.job = { phase: "running", serial: F.jobSerial, message: "Setting up Ghost Kitchen…" };
    return { accepted: true, setupId: id };
  },
  "setup.pairing": () => ({ link: "https://app.example/#connect=fixture", qr: [] }),
  "setup.invited-teams": () => F.invitations,
  "setup.channel-agents.read": () => ({ snapshot: membership(), results: null }),
  "setup.agents.read": () => ({ list: { owner: ${JSON.stringify(OWNER)}, agents: [], warnings: [] }, pending: null, added: null }),
  "setup.channel-members.read": () => F.granted.includes("channel-members")
    ? { snapshot: roster(), results: null }
    : { unavailable: F.granted.length || F.gatewayState === "ready" ? "permission_missing" : "permission_missing" },
};
globalThis.__rpc = async (name, input) => {
  F.calls.push(name);
  const handler = handlers[name];
  if (!handler) throw new Error("fixture: " + name + " is not seeded");
  return structuredClone(await handler(input));
};
// Test-side controls for what a real operator, daemon or job would do.
F.finishJob = (patch) => { F.jobSerial += 1; F.credentialSetup = { ...F.credentialSetup, phase: "done" }; F.job = { phase: "done", serial: F.jobSerial, message: "Setup complete." }; Object.assign(F, patch); };
`;
const css = `body{margin:0;padding:12px;font:16px sans-serif}.card{border:1px solid #ccc;border-radius:8px;margin:8px 0}
.row{display:flex;gap:12px;align-items:center;padding:8px 12px;border-top:1px solid #eee}.text{flex:1}.hint{color:#555;font-size:14px}.error{color:#b00020}
.simulated{margin:8px 0;padding:8px 12px;border:2px dashed #a60;color:#730}h2{font-size:18px;margin:16px 0 4px}`;

let browser, page, evidence;
async function open(viewport) {
  const { build } = require("esbuild");
  const outfile = join(root, `journey-${viewport.width}.js`);
  await writeFile(join(root, "entry.tsx"), entry);
  await writeFile(join(root, "host-ui.jsx"), hostUi);
  await writeFile(join(root, "rpc.js"), `import React from "react";
const calls = new Map();
// Stable per contract, like the host: Setup polls from an effect keyed on the function.
export const useRpc = (contract) => { if (!calls.has(contract.name)) calls.set(contract.name, (input) => globalThis.__rpc(contract.name, input)); return calls.get(contract.name); };
const settings = { status: "ready", revision: "1", values: { enabled: true, relay: "wss://relay.example", manager: "c".repeat(64), bundleDirectory: "/bundle" }, save: async () => true };
export const useSettings = () => settings;
export const openExternalUrl = () => {};`);
  await writeFile(join(root, "rn.jsx"), `import React from "react";
export { View, Pressable } from "./host-ui.jsx";
export const Text = ({ children, accessibilityRole, accessibilityLiveRegion, "aria-hidden": hidden }) => <p role={accessibilityRole === "header" ? "heading" : accessibilityRole} aria-live={accessibilityLiveRegion} aria-hidden={hidden}>{children}</p>;`);
  await build({
    entryPoints: [join(root, "entry.tsx")], outfile, bundle: true, platform: "browser", format: "iife", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error", define: { "process.env.NODE_ENV": '"development"' },
    plugins: [{ name: "host", setup(b) {
      b.onResolve({ filter: /^@getpaseo\/plugin\/client$/ }, () => ({ path: join(root, "rpc.js") }));
      b.onResolve({ filter: /^@getpaseo\/plugin\/client\/ui$/ }, () => ({ path: join(root, "host-ui.jsx") }));
      b.onResolve({ filter: /^react-native$/ }, () => ({ path: join(root, "rn.jsx") }));
      b.onResolve({ filter: /^\.\/(bundle-updates|workspace-requests|registered-settings|agent-settings|workspaces|new-workspace|team-channel)$/ }, ({ path, importer }) => importer.endsWith("/client/setup.tsx") ? { path, namespace: "stub" } : undefined);
      b.onLoad({ filter: /.*/, namespace: "stub" }, ({ path }) => ({ loader: "js", contents: `export const ${{ "./bundle-updates": "BundleUpdates", "./workspace-requests": "WorkspaceRequestInbox", "./registered-settings": "RegisteredSettingsEditor", "./agent-settings": "AgentSettingsEditor", "./workspaces": "Workspaces", "./new-workspace": "NewWorkspace", "./team-channel": "TeamChannel" }[path]} = () => null;` }));
    } }],
  });
  const playwright = createRequire(import.meta.url)(playwrightPath);
  // --no-sandbox is for a disposable container only.
  browser = await playwright.chromium.launch({ args: ["--no-sandbox"] });
  page = await browser.newPage({ viewport });
  page.setDefaultTimeout(8000);
  if (process.env.JOURNEY_DEBUG) { page.on("console", m => console.log("PAGE", m.text().slice(0, 300))); page.on("pageerror", e => console.log("PAGEERR", String(e).slice(0, 300))); }
  await page.setContent(`<style>${css}</style><div id="app"></div>`);
  await page.addScriptTag({ content: fixtureSource });
  await page.addScriptTag({ path: outfile });
}

const buttons = () => page.evaluate(() => [...document.querySelectorAll("button")].map(b => b.textContent));
const bodyText = () => page.evaluate(() => document.body.innerText);
const click = async (name) => {
  try { await page.getByRole("button", { name, exact: true }).first().click(); }
  catch (error) { if (process.env.JOURNEY_DEBUG) console.log("BUTTONS", JSON.stringify(await buttons()), (await bodyText()).slice(0, 1500)); throw error; }
};
const orderOf = async (labels) => page.evaluate((labels) => {
  const html = document.body.innerText;
  return labels.map(label => html.indexOf(label));
}, labels);
const step = (record, label, extra = {}) => record.push({ label, ...extra });

async function shot(name) {
  if (!evidenceDir) return;
  await mkdir(evidenceDir, { recursive: true });
  return name;
}

for (const [device, viewport] of Object.entries(VIEWPORTS)) {
  test(`${device} ${viewport.width}x${viewport.height}: fresh enrollment from zero channels to Ready, then the simulated hosted reply`, { skip }, async () => {
    await open(viewport);
    const record = [];
    try {
      await page.evaluate(() => mountView("personal"));
      if (process.env.JOURNEY_DEBUG) { await page.waitForTimeout(1500); console.log("CALLS", await page.evaluate(() => { const c = window.__F.calls; return [c.length, c.slice(0, 12)]; })); }
      // Identity first. Nothing about channels exists yet.
      await page.getByRole("button", { name: "Create identity", exact: true }).waitFor();
      step(record, "Create identity");
      await click("Create identity");
      await page.getByRole("button", { name: "Copy owner public key", exact: true }).waitFor();
      step(record, "Copy owner public key");
      await click("Copy owner public key");
      await page.getByRole("button", { name: "Check Ghost Kitchen access", exact: true }).waitFor();
      step(record, "Check Ghost Kitchen access");
      await click("Check Ghost Kitchen access");
      for (const [label, value] of [["Agent GitHub token", "github_pat_fixture"], ["Git name", "Ada Fixture"], ["Git email", "ada@example.test"], ["Agent 1Password service account token", "ops_fixture"]])
        await page.getByLabel(label, { exact: true }).fill(value);
      step(record, "Run setup");
      await click("Run setup");
      await page.waitForFunction(() => window.__F.starts.length === 1);
      assert.deepEqual(Object.keys(await page.evaluate(() => window.__F.starts[0].credentials)).sort(), ["git_email", "git_name", "github_token", "op_token"]);
      // The disposable manager finishes the job; the gateway is enrolled and admitted with an empty grant.
      await page.evaluate(({ gateway }) => window.__F.finishJob({ gatewayState: "ready", gateway: { pubkey: gateway, admitted: true, permissions: [] }, profile: { stored: true, github_token: true, git_signing_key: true, via_profile: true, op_token: true, git_name: "Ada Fixture", git_email: "ada@example.test", models: [], paseo_via_profile: false, paseo_op_token: false, paseo_github_read_token: false } }), { gateway: GATEWAY });
      await page.getByRole("button", { name: "Copy pairing link", exact: true }).waitFor();
      step(record, "Copy pairing link");
      await click("Copy pairing link");
      // Unknown read: the status says so and offers Refresh status; nobody is shown as missing.
      await page.evaluate(() => { window.__F.catalogError = true; });
      await page.getByRole("button", { name: "Refresh Ghost Kitchen access and channels", exact: true }).first().waitFor();
      assert.match(await bodyText(), /Refresh Ghost Kitchen access and channels before changing setup\./);
      step(record, "Refresh Ghost Kitchen access and channels");
      await click("Refresh Ghost Kitchen access and channels");
      await page.getByRole("button", { name: "Open channels and agents", exact: true }).waitFor();
      assert.match(await bodyText(), /Next: deploy a starter team or ask to join a channel\./);
      assert.doesNotMatch(await bodyText(), /before changing setup\./, "the unknown state cleared");
      step(record, "Open channels and agents");
      await click("Open channels and agents");
      // Zero channels: a starter team or an invitation.
      const peopleLabels = ["Check invitations", "Deploy starter team"];
      for (const label of peopleLabels) await page.getByRole("button", { name: label, exact: true }).first().waitFor();
      const order = await orderOf(["Starter team and import", "Deploy starter team"]);
      assert.ok(order.every(i => i >= 0));
      step(record, "Check invitations");
      await click("Check invitations");
      await page.getByLabel("Developer handle", { exact: true }).fill("ada-fixture");
      step(record, "Deploy starter team");
      await click("Deploy starter team");
      await page.waitForFunction(() => window.__F.starts.length === 2);
      assert.equal(await page.evaluate(() => window.__F.starts[1].operation), "starter");
      await page.evaluate(({ team, scout }) => window.__F.finishJob({ channels: [{ channel_id: team, name: "team", private: true, solo: true, type: "stream" }], agents: [{ pubkey: scout, name: "Scout" }] }), { team: TEAM, scout: SCOUT });
      await page.getByRole("button", { name: "Prepare a workspace", exact: true }).waitFor();
      assert.match(await bodyText(), /Next: prepare a workspace on a channel\./);
      assert.match(await bodyText(), /a prepared workspace, then open the workspace in Paseo and choose the agent/);
      step(record, "Prepare a workspace");
      await click("Prepare a workspace");
      await page.getByLabel("Existing team channel", { exact: true }).or(page.getByLabel("Workspace for this channel", { exact: true })).first().waitFor();
      await page.getByLabel("Existing team channel", { exact: true }).selectOption(TEAM);
      await page.getByLabel("Remote agent", { exact: true }).selectOption(SCOUT);
      step(record, "Prepare workspace");
      await click("Prepare workspace");
      await page.waitForFunction(() => window.__F.starts.length === 3);
      assert.equal(await page.evaluate(() => window.__F.starts[2].operation), "workspace");
      await page.evaluate(({ team, scout }) => window.__F.finishJob({
        workspaces: [{ slug: "team-main", directory: "team-main", channel: team, shared: false, sources: [] }],
        readyWorkspace: { slug: "team-main", directory: "team-main", channel: team, shared: false, agent: { pubkey: scout, name: "Scout" } },
      }), { team: TEAM, scout: SCOUT });
      await page.getByText("Ready: open your workspace to start a chat.").waitFor();
      step(record, "Ready", { text: "Ready: open your workspace to start a chat." });
      const readyText = await bodyText();
      assert.match(readyText, /On the hosted daemon, open team-main and choose Scout\./);
      step(record, "On the hosted daemon, open team-main and choose Scout.");
      // Hosted side: the owner opens the workspace, picks the agent and a fixture shows a SIMULATED reply.
      await page.evaluate(() => { window.__F.granted = ["channel-members"]; mountView("hosted"); });
      await page.getByLabel("Channel", { exact: true }).waitFor();
      await page.evaluate(() => { const p = document.createElement("div"); p.className = "simulated"; p.id = "simulated-reply"; p.textContent = "SIMULATED fixture reply from Scout. Nothing was delivered by a real relay, daemon or provider."; document.body.append(p); });
      assert.match(await page.locator("#simulated-reply").innerText(), /^SIMULATED/);
      step(record, "Hosted: People in channels shows #team; reply is a labelled simulation, not real delivery");
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth) <= viewport.width);
      evidence[device] = { ...(evidence[device] ?? {}), viewport, fresh: record };
    } finally { await browser.close(); }
  });

  test(`${device} ${viewport.width}x${viewport.height}: Missing permission -> Review permissions from expanded management -> save -> hosted Refresh`, { skip }, async () => {
    await open(viewport);
    const record = [];
    try {
      // A returning, enrolled owner whose grant has no Manage channel members.
      await page.evaluate(({ gateway, team, scout }) => {
        const F = window.__F;
        F.identity = { source: "saved", pubkey: "a1".repeat(32) }; F.admission = "admitted"; F.gatewayState = "ready";
        F.gateway = { pubkey: gateway, admitted: true, permissions: ["channel-create"] };
        F.profile = { stored: true, github_token: true, git_signing_key: true, via_profile: true, op_token: true, git_name: "Ada Fixture", git_email: "ada@example.test", models: [], paseo_via_profile: false, paseo_op_token: false, paseo_github_read_token: false };
        F.channels = [{ channel_id: team, name: "team", private: true, solo: true, type: "stream" }]; F.agents = [{ pubkey: scout, name: "Scout" }];
        F.granted = ["channel-create"]; mountView("hosted");
      }, { gateway: GATEWAY, team: TEAM, scout: SCOUT });
      const denial = page.locator(".card").filter({ hasText: "Missing permission" }).first();
      await denial.waitFor();
      const denialText = await denial.innerText();
      assert.match(denialText, /Missing permission/);
      assert.match(denialText, /Ghost Kitchen Setup → Channels and agents → Review permissions/);
      assert.ok(await denial.getByRole("button", { name: "Refresh", exact: true }).isVisible(), "Refresh shows with the reason and the path");
      const box = await denial.boundingBox();
      step(record, "Hosted People in channels: Missing permission, path and Refresh together", { height: Math.round(box.height), width: Math.round(box.width) });
      if (evidenceDir) { await mkdir(evidenceDir, { recursive: true }); await denial.screenshot({ path: join(evidenceDir, `hosted-permission-missing-${device}.png`) }); }
      // Personal host: expanded management panels sit above Credentials & API keys.
      await page.evaluate(() => mountView("personal"));
      await click("Manage channels and agents");
      await page.getByText("Agents in channels").first().waitFor();
      const shortcut = page.getByRole("button", { name: "Review permissions", exact: true }).first();
      await shortcut.scrollIntoViewIfNeeded();
      await shortcut.click();
      const toggle = page.getByLabel("Manage channel members", { exact: true });
      await toggle.waitFor();
      const where = await page.evaluate(() => {
        const rect = el => { const r = el.getBoundingClientRect(); return { top: r.top, bottom: r.bottom, left: r.left, right: r.right }; };
        const button = [...document.querySelectorAll("button")].find(b => b.textContent === "Hide permissions");
        const box = document.querySelector('input[aria-label="Manage channel members"]');
        const credentials = [...document.querySelectorAll("button")].find(b => b.textContent === "Edit enrollment and credentials");
        return { shortcut: rect(button), toggle: rect(box), credentials: rect(credentials), innerHeight: innerHeight, innerWidth: innerWidth };
      });
      // The switch is right under the shortcut and not a section away below the expanded panels.
      assert.ok(where.toggle.top > where.shortcut.top, "the switch follows the shortcut");
      assert.ok(where.toggle.top - where.shortcut.top < where.innerHeight, `the switch is within one screen of the shortcut (${Math.round(where.toggle.top - where.shortcut.top)}px)`);
      assert.ok(where.credentials.top > where.toggle.top, "the credentials section is below the inline form, not the other way round");
      assert.ok(where.toggle.left >= 0 && where.toggle.right <= where.innerWidth, "inside the viewport horizontally");
      // Keyboard focus reaches the switch from the shortcut without leaving the form.
      // The same control now reads Hide permissions; focus starts there.
      await page.getByRole("button", { name: "Hide permissions", exact: true }).first().focus();
      let reached = null;
      for (let i = 0; i < 6 && reached !== "Manage channel members"; i++) { await page.keyboard.press("Tab"); reached = await page.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? document.activeElement?.textContent); }
      assert.equal(reached, "Manage channel members", "Tab from the shortcut reaches the switch within a few stops");
      await page.keyboard.press("Space");
      assert.equal(await toggle.isChecked(), true);
      // A mixed change is shown truthfully before saving, with an accessible save action.
      const save = page.getByRole("button", { name: "Save permissions", exact: true });
      assert.ok(await save.isVisible());
      assert.match(await bodyText(), /Right now it can [^]*After saving it could[^]*delegation stays active and your agents’ prompts are unchanged/);
      await save.scrollIntoViewIfNeeded();
      const saveBox = await save.boundingBox();
      assert.ok(saveBox.width >= 44 || viewport.width > 600, "the save action is a real tap target");
      step(record, "Review permissions: switch and Save permissions render inline under the shortcut", {
        switchBelowShortcutPx: Math.round(where.toggle.top - where.shortcut.top), innerHeight: where.innerHeight, tabReachedSwitch: true,
      });
      if (evidenceDir) await page.locator(".card").filter({ has: page.getByLabel("Manage channel members", { exact: true }) }).first().screenshot({ path: join(evidenceDir, `review-permissions-inline-${device}.png`) });
      await save.click();
      await page.waitForFunction(() => window.__F.starts.length === 1);
      assert.deepEqual(await page.evaluate(() => window.__F.starts[0].gatewayPermissions), ["channel-create", "channel-members"]);
      assert.deepEqual(await page.evaluate(() => window.__F.starts[0].credentials), {});
      // The disposable relay now has the grant; hosted Refresh recovers.
      await page.evaluate(() => { window.__F.finishJob({ gateway: { ...window.__F.gateway, permissions: ["channel-create", "channel-members"] } }); mountView("hosted"); });
      // The hosted view still reads the relay as it was before the grant synced.
      await page.getByText("Missing permission").first().waitFor();
      await page.evaluate(() => { window.__F.granted = ["channel-create", "channel-members"]; });
      await click("Refresh");
      await page.getByLabel("Channel", { exact: true }).waitFor();
      assert.doesNotMatch(await bodyText(), /Missing permission/);
      step(record, "Hosted Refresh after Save permissions: roster loads, Missing permission is gone");
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth) <= viewport.width);
      evidence[device] = { ...(evidence[device] ?? {}), viewport, permission: record };
    } finally { await browser.close(); }
  });
}

evidence = {};
after(async () => {
  if (!evidenceDir || !Object.keys(evidence).length) return;
  await mkdir(evidenceDir, { recursive: true });
  await writeFile(join(evidenceDir, "onboarding-journey.json"), JSON.stringify({
    simulated: true,
    notes: [
      "Disposable fixture: in-memory rpc, plain React DOM host UI. No relay, daemon, provider, grant, credential or agent reply is real.",
      "The hosted reply is a placeholder drawn by the harness; it is not evidence of delivery.",
    ],
    evidence,
  }, null, 2) + "\n");
});
