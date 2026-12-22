import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { randomUUID } from "node:crypto";
import { after, test } from "node:test";

// Disposable-fixture journey in a real browser, on a desktop and a phone viewport:
//   1. a brand-new owner: Create identity -> Check Ghost Kitchen access -> Run setup -> pairing,
//      then Ghost Kitchen status from zero channels to Ready;
//   2. a returning owner whose hosted People in channels shows Missing permission: the owner
//      opens Manage channels and agents, uses Review permissions, saves, and hosted Refresh recovers.
// The REAL Ghost Kitchen Setup (client/setup.tsx), Agents, Agents in channels and People in
// channels and WorkspaceScreen are bundled with fixture host APIs and React DOM primitives.
// Nothing is delivered. The hosted chat (choose agent -> Send -> close and reopen) is a
// disposable host with decoy workspaces and agents and a recorded transport; its labelled SIMULATED reply is
// derived only from the workspace, agent and text of the recorded send. Negative controls break each link.
// Nothing here proves a real relay, daemon, provider or agent reply.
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
export const Action = ({ children, onPress }) => <button onClick={onPress}>{children}</button>;
export const Modal = Object.assign(({ open, children }) => open ? children : null, { Content: React.Fragment });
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
import { HostShell } from "./host-app.jsx";
let root;
globalThis.mountView = (name) => {
  root?.unmount();
  root = createRoot(document.getElementById("app"));
  root.render(name === "host" ? <HostShell /> : name === "hosted" ? <ChannelMembers hosted targetRevision="t1" disabled={false} job={null} /> : <BuzzSetup theme={{ colors: { foreground: "#111", foregroundMuted: "#555" } }} />);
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
  "channels.workspace.discover": () => H.entries(),
  "channels.workspace.viewer-role": ({ channel }) => ({ role: H.entries().some(e => e.channel === channel) ? "owner" : null }),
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
// Real discovery UI, fixture RPC and host index. Each invalid candidate precedes the valid ref.
const H = globalThis.__H = { fault: null, opens: [], transport: [], store: {}, host: { id: "server-hosted" } };
H.entries = () => [
  { slug: "scratch", directory: "scratch", channel: "22222222-2222-4222-8222-222222222222" },
  ...F.workspaces,
].map(w => ({ name: w.slug, directory: "/host/" + w.directory, channel: w.channel, guest: false }));
H.refs = () => {
  const [other, prepared] = H.entries();
  const target = { hostId: H.host.id, directory: prepared.directory + "/", slug: prepared.name };
  return [
    { id: "ws-other", hostId: H.host.id, directory: other.directory, slug: other.name },
    { ...target, id: "ws-foreign", hostId: "server-other" },
    { ...target, id: "ws-archived", archivingAt: 1 },
    { ...target, id: "ws-background", background: true },
    { ...target, id: "ws-prepared" },
  ];
};
// The simulated chat records submissions and derives its reply from the recorded request.
H.agents = () => [{ pubkey: "2".repeat(64), name: "Ranger" }, { pubkey: "3".repeat(64), name: "Scout Archive" }, ...F.agents];
H.key = (workspace, agent) => workspace + "/" + agent;
H.read = (key) => { H.transport.push({ kind: "chat.read", thread: key }); return structuredClone(H.store[key] ?? []); };
H.send = (request) => {
  H.transport.push({ kind: "chat.send", workspace: request.workspace, agent: request.agent, text: request.text });
  const thread = (H.store[H.key(request.workspace, request.agent)] ??= []);
  if (H.fault !== "dropPersist") thread.push({ sender: ${JSON.stringify(OWNER)}, text: request.text });
  const agent = H.agents().find(a => a.pubkey === request.agent);
  setTimeout(() => thread.push({ sender: request.agent, text: "SIMULATED reply from " + agent.name + " in " + request.workspace + ': received "' + request.text + '"' }), 30);
};
// Test-side controls for what a real operator, daemon or job would do.
F.finishJob = (patch) => { F.jobSerial += 1; F.credentialSetup = { ...F.credentialSetup, phase: "done" }; F.job = { phase: "done", serial: F.jobSerial, message: "Setup complete." }; Object.assign(F, patch); };
`;

// Plain React DOM stand-in for the Paseo host chrome that Setup's Ready text points at. Not product code.
const hostApp = `import React, { useState } from "react";
import { WorkspaceScreen } from ${JSON.stringify(here("../images/paseo-daemon/channels/client/discovery.tsx"))};
const H = globalThis.__H;
const nameOf = (pubkey) => (H.agents().find(a => a.pubkey === pubkey)?.name) ?? "Unknown";
function Chat({ workspace, agent, onClose }) {
  const key = H.key(workspace, agent.pubkey);
  const [messages, setMessages] = useState(() => H.read(key));
  const [draft, setDraft] = useState("");
  const send = () => {
    if (H.fault === "omitSend" || !draft.trim()) return;
    H.send({ workspace, agent: agent.pubkey, text: draft });
    setDraft("");
    setMessages(H.read(key));
    setTimeout(() => setMessages(H.read(key)), 80);
  };
  return <main>
    <h1>{workspace + " with " + agent.name}</h1>
    <ul aria-label="Messages">{messages.map((m, i) => <li key={i}><strong>{m.sender === "` + JSON.stringify(OWNER).slice(1, -1) + `" ? "You" : nameOf(m.sender)}</strong>{": " + m.text}</li>)}</ul>
    <textarea aria-label="Message" value={draft} onChange={e => setDraft(e.target.value)} />
    <button onClick={send}>Send</button>
    <button onClick={onClose}>Close thread</button>
  </main>;
}
export function HostShell() {
  const [step, setStep] = useState({ name: "home" });
  if (step.name === "home") return <main>
    <h1>Open a workspace</h1>
    <WorkspaceScreen host={H.host} navigation={{ openWorkspace(destination) {
      const call = H.fault === "wrongWorkspace" ? { ...destination, workspaceId: "ws-other" } : destination;
      H.opens.push({ ...call });
      const ref = H.refs().find(w => w.hostId === call.serverId && w.id === call.workspaceId);
      if (ref) setStep({ name: "agent", slug: ref.slug });
    } }} />
  </main>;
  if (step.name === "agent") return <main>
    <h1>{"Choose an agent for " + step.slug}</h1>
    <ul aria-label="Agents">{H.agents().map(a => <li key={a.pubkey}><button onClick={() => setStep({ name: "chat", slug: step.slug, agent: H.fault === "wrongAgent" ? H.agents()[0] : a })}>{"Chat with " + a.name}</button></li>)}</ul>
  </main>;
  return <Chat workspace={step.slug} agent={step.agent} onClose={() => setStep({ name: "home" })} />;
}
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
  await writeFile(join(root, "host-app.jsx"), hostApp);
  await writeFile(join(root, "rpc.js"), `import React from "react";
export const useWorkspaces = ({ where }) => globalThis.__H.refs().filter(where);
const calls = new Map();
// Stable per contract, like the host: Setup polls from an effect keyed on the function.
export const useRpc = (contract) => { if (!calls.has(contract.name)) calls.set(contract.name, (input) => globalThis.__rpc(contract.name, input)); return calls.get(contract.name); };
const settings = { status: "ready", revision: "1", values: { enabled: true, relay: "wss://relay.example", manager: "c".repeat(64), bundleDirectory: "/bundle" }, save: async () => true };
export const useSettings = () => settings;
export const openExternalUrl = () => {};`);
  await writeFile(join(root, "rn.jsx"), `import React from "react";
export { View, View as ScrollView, Pressable } from "./host-ui.jsx";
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


// Setup's Ready text names the prepared workspace and agent; the hosted chat is driven from that text through
// the host's visible controls. fault (negative controls only) breaks one link of the disposable host.
async function firstChat(viewport, record, label, fault = null) {
  const ready = await bodyText();
  const [, slug, agentName] = ready.match(/open (\S+) and choose (.+?)\./) ?? [];
  assert.ok(slug && agentName, "Ready names the workspace and the agent to choose");
  const message = `first chat ${label} ${randomUUID().slice(0, 8)}`;
  const expectedReply = `SIMULATED reply from ${agentName} in ${slug}: received "${message}"`;
  await page.evaluate((fault) => { window.__H.fault = fault; window.__H.transport.length = 0; mountView("host"); }, fault);
  const expectedOpens = [];
  const open = async () => {
    await page.getByRole("heading", { name: "Open a workspace", exact: true }).waitFor();
    const row = page.locator(".row").filter({ has: page.getByText(slug, { exact: true }) });
    await row.getByRole("button", { name: "Open", exact: true }).click();
    expectedOpens.push({ serverId: "server-hosted", workspaceId: "ws-prepared" });
    await page.waitForFunction(count => window.__H.opens.length >= count, expectedOpens.length);
    assert.deepEqual(await page.evaluate(() => window.__H.opens), expectedOpens, "exact workspace navigation");
    await page.getByRole("heading", { name: `Choose an agent for ${slug}`, exact: true }).waitFor();
    await page.getByRole("button", { name: `Chat with ${agentName}`, exact: true }).click();
    await page.getByRole("heading", { name: `${slug} with ${agentName}`, exact: true }).waitFor();
  };
  await open();
  step(record, `Hosted: Open ${slug}, choose ${agentName} from a list with decoy workspaces and agents`);
  await page.getByLabel("Message", { exact: true }).fill(message);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const messages = page.getByRole("list", { name: "Messages", exact: true });
  await messages.getByRole("listitem").filter({ hasText: expectedReply }).waitFor();
  step(record, "Hosted: Send; the simulated reply arrives in the same thread");
  await page.getByRole("button", { name: "Close thread", exact: true }).click();
  await open();
  const rows = await messages.getByRole("listitem").evaluateAll(items => items.map(item => ({ sender: item.querySelector("strong").textContent, text: item.textContent.slice(item.querySelector("strong").textContent.length + 2) })));
  assert.deepEqual(rows, [{ sender: "You", text: message }, { sender: agentName, text: expectedReply }], "the reopened thread shows the persisted message and the matching reply");
  const { transport, store } = await page.evaluate(() => ({ transport: window.__H.transport, store: window.__H.store }));
  const sends = transport.filter(entry => entry.kind === "chat.send");
  assert.deepEqual(sends, [{ kind: "chat.send", workspace: slug, agent: SCOUT, text: message }], "exactly one send, to the prepared workspace and agent");
  assert.deepEqual(store[`${slug}/${SCOUT}`].map(entry => entry.sender), [OWNER, SCOUT], "persisted senders are the owner then the chosen agent");
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth) <= viewport.width);
  step(record, "Hosted: Close thread and reopen; persisted sender and matching reply are shown again");
  return {
    simulated: "reply text is derived by the disposable host from the workspace, agent and text in the recorded send; no relay, daemon or provider",
    navigation: await page.evaluate(() => window.__H.opens),
    decoyWorkspaces: ["scratch", "wrong host", "archiving", "background"],
    decoyAgents: ["Ranger", "Scout Archive"],
    workspace: slug, agent: agentName,
    send: { ...sends[0], text: sends[0].text.replace(message.split(" ").pop(), "<nonce>") },
    reopenedThread: rows.map(row => ({ sender: row.sender, text: row.text.replaceAll(message.split(" ").pop(), "<nonce>") })),
    persistedSenders: store[`${slug}/${SCOUT}`].map(entry => (entry.sender === OWNER ? "owner" : "chosen agent")),
    transportKinds: transport.map(entry => entry.kind),
  };
}

// Keyboard evidence: what the browser itself focused, and where it is on screen.
const focusNow = () => page.evaluate(() => {
  const el = document.activeElement;
  if (!el || el === document.body) return { tag: "body" };
  const r = el.getBoundingClientRect();
  return { tag: el.tagName.toLowerCase(), type: el.getAttribute("type"), name: el.getAttribute("aria-label") ?? el.textContent.trim(), checked: el.checked,
    rect: { top: r.top, bottom: r.bottom, left: r.left, right: r.right, width: r.width, height: r.height }, viewport: { width: innerWidth, height: innerHeight } };
});
function inView(stop, what) {
  const { rect, viewport } = stop;
  assert.ok(rect, `${what}: an element has focus`);
  assert.ok(rect.width > 0 && rect.height > 0, `${what}: nonzero bounds ${JSON.stringify(rect)}`);
  assert.ok(rect.top >= 0 && rect.bottom <= viewport.height, `${what}: inside the viewport vertically ${JSON.stringify(rect)} of ${viewport.height}`);
  assert.ok(rect.left >= 0 && rect.right <= viewport.width, `${what}: inside the viewport horizontally ${JSON.stringify(rect)} of ${viewport.width}`);
}
const round = (stop) => ({ element: stop.name, tag: stop.tag, bounds: Object.fromEntries(Object.entries(stop.rect).map(([k, v]) => [k, Math.round(v)])), viewport: stop.viewport });
// Natural Tab presses only; every stop on the way must itself be on screen.
async function tabTo(name, max) {
  const stops = [];
  for (let i = 0; i < max; i++) {
    await page.keyboard.press("Tab");
    const stop = await focusNow();
    inView(stop, `Tab stop ${i + 1} (${stop.name})`);
    stops.push(stop);
    if (stop.name === name) return { stop, tabs: i + 1, passed: stops.slice(0, -1).map(s => s.name) };
  }
  assert.fail(`Tab did not reach ${name} within ${max} presses; saw ${JSON.stringify(stops.map(s => s.name))}`);
}

// A returning, enrolled owner whose grant has no Manage channel members.
const seedReturning = () => page.evaluate(({ gateway, team, scout }) => {
  const F = window.__F;
  F.identity = { source: "saved", pubkey: "a1".repeat(32) }; F.admission = "admitted"; F.gatewayState = "ready";
  F.gateway = { pubkey: gateway, admitted: true, permissions: ["channel-create"] };
  F.profile = { stored: true, github_token: true, git_signing_key: true, via_profile: true, op_token: true, git_name: "Ada Fixture", git_email: "ada@example.test", models: [], paseo_via_profile: false, paseo_op_token: false, paseo_github_read_token: false };
  F.channels = [{ channel_id: team, name: "team", private: true, solo: true, type: "stream" }]; F.agents = [{ pubkey: scout, name: "Scout" }];
  F.granted = ["channel-create"];
}, { gateway: GATEWAY, team: TEAM, scout: SCOUT });

// An enrolled owner with a prepared workspace: the state the fresh journey ends in.
const seedReady = () => page.evaluate(({ gateway, team, scout }) => {
  const F = window.__F;
  F.identity = { source: "saved", pubkey: "a1".repeat(32) }; F.admission = "admitted"; F.gatewayState = "ready";
  F.gateway = { pubkey: gateway, admitted: true, permissions: [] };
  F.profile = { stored: true, github_token: true, git_signing_key: true, via_profile: true, op_token: true, git_name: "Ada Fixture", git_email: "ada@example.test", models: [], paseo_via_profile: false, paseo_op_token: false, paseo_github_read_token: false };
  F.channels = [{ channel_id: team, name: "team", private: true, solo: true, type: "stream" }]; F.agents = [{ pubkey: scout, name: "Scout" }];
  F.workspaces = [{ slug: "team-main", directory: "team-main", channel: team, shared: false, sources: [] }];
  F.readyWorkspace = { slug: "team-main", directory: "team-main", channel: team, shared: false, agent: { pubkey: scout, name: "Scout" } };
  mountView("personal");
}, { gateway: GATEWAY, team: TEAM, scout: SCOUT });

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
      const chat = await firstChat(viewport, record, device);
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth) <= viewport.width);
      evidence[device] = { ...(evidence[device] ?? {}), viewport, fresh: record, chat };
    } finally { await browser.close(); }
  });

  for (const fault of ["wrongWorkspace", "wrongAgent", "omitSend", "dropPersist"]) {
    test(`${device} ${viewport.width}x${viewport.height}: negative control, hosted first chat fails when ${fault}`, { skip }, async () => {
      await open(viewport);
      try {
        await seedReady();
        await page.getByText("Ready: open your workspace to start a chat.").waitFor();
        page.setDefaultTimeout(1500);
        await assert.rejects(() => firstChat(viewport, [], device, fault), (error) => {
          if (process.env.JOURNEY_DEBUG) console.log("NEGATIVE", fault, error.name, String(error.message).split("\n")[0].slice(0, 160));
          // A failed proof, not a typo in the harness.
          return error.name === "AssertionError" || error.name === "TimeoutError";
        }, `${fault} must fail the first-chat proof`);
      } finally { await browser.close(); }
    });
  }

  test(`${device} ${viewport.width}x${viewport.height}: Missing permission -> Review permissions from expanded management -> save -> hosted Refresh`, { skip }, async () => {
    await open(viewport);
    const record = [];
    try {
      await seedReturning();
      await page.evaluate(() => mountView("hosted"));
      const denial = page.locator(".card").filter({ hasText: "Missing permission" }).first();
      await denial.waitFor();
      const denialText = await denial.innerText();
      assert.match(denialText, /Missing permission/);
      assert.match(denialText, /Ghost Kitchen Setup → Channels and agents → Review permissions/);
      assert.ok(await denial.getByRole("button", { name: "Refresh", exact: true }).isVisible(), "Refresh shows with the reason and the path");
      const box = await denial.boundingBox();
      step(record, "Hosted People in channels: Missing permission, path and Refresh together", { height: Math.round(box.height), width: Math.round(box.width) });
      if (evidenceDir) { await mkdir(evidenceDir, { recursive: true }); await denial.screenshot({ path: join(evidenceDir, `hosted-permission-missing-${device}.png`) }); }
      // Personal host, keyboard only, on a fresh page so no screenshot or earlier scroll positions the page.
      // Nothing here calls focus(), scrolls, or uses a locator action; the browser moves focus and scroll itself.
      await browser.close();
      await open(viewport);
      await seedReturning();
      await page.evaluate(() => mountView("personal"));
      await page.getByRole("button", { name: "Manage channels and agents", exact: true }).waitFor({ state: "attached" });
      const keyboard = {};
      const manage = await tabTo("Manage channels and agents", 150);
      keyboard.tabStopsFromTopToManage = manage.tabs;
      await page.keyboard.press("Enter");
      await page.getByText("Agents in channels").first().waitFor({ state: "attached" });
      const afterManage = await focusNow();
      assert.equal(afterManage.name, "Hide channel and agent tools", "focus stays on the management control, now expanded");
      inView(afterManage, "management control after expanding");
      const review = await tabTo("Review permissions", 4);
      keyboard.reviewPermissions = round(review.stop);
      await page.keyboard.press("Enter");
      const afterReview = await focusNow();
      assert.deepEqual([afterReview.tag, afterReview.name], ["button", "Hide permissions"], "right after Review permissions, focus is on that same control, now Hide permissions");
      inView(afterReview, "Hide permissions right after activation");
      keyboard.afterActivation = round(afterReview);
      const toggleStop = await tabTo("Manage channel members", 6);
      assert.deepEqual([toggleStop.stop.tag, toggleStop.stop.type], ["input", "checkbox"]);
      assert.equal(toggleStop.stop.checked, false, "the permission starts off");
      keyboard.switch = { ...round(toggleStop.stop), tabsFromShortcut: toggleStop.tabs, passed: toggleStop.passed };
      await page.keyboard.press("Space");
      const toggled = await focusNow();
      inView(toggled, "Manage channel members after Space");
      assert.deepEqual([toggled.tag, toggled.type], ["input", "checkbox"]);
      keyboard.afterSpace = { ...round(toggled), checked: toggled.checked };
      assert.equal(toggled.name, "Manage channel members", "focus stays on the switch after Space");
      assert.equal(toggled.checked, true, "Space turned the switch on");
      // A mixed change is shown truthfully before saving, with an accessible save action.
      assert.match(await bodyText(), /Right now it can [^]*After saving it could[^]*delegation stays active and your agents’ prompts are unchanged/);
      const saveStop = await tabTo("Save permissions", 6);
      assert.equal(saveStop.stop.tag, "button");
      inView(saveStop.stop, "Save permissions before activation");
      assert.ok(saveStop.stop.rect.width >= 44 || viewport.width > 600, "the save action is a real tap target");
      keyboard.save = { ...round(saveStop.stop), tabsFromSwitch: saveStop.tabs, passed: saveStop.passed };
      step(record, "Review permissions by keyboard: Tab reaches the switch, Space turns it on, Tab reaches Save permissions, all focused inside the viewport", { keyboard });
      // Screenshots may scroll, so they come only after every focus and bounds assertion above.
      if (evidenceDir) await page.locator(".card").filter({ has: page.getByLabel("Manage channel members", { exact: true }) }).first().screenshot({ path: join(evidenceDir, `review-permissions-inline-${device}.png`) });
      await page.keyboard.press("Enter");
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
      "Simulated: discovery and role RPCs, workspace index, host navigation, agent picker and thread chrome, the hosted daemon and the reply. The reply is derived by the fixture from the workspace, agent and text of the recorded send; it is not evidence of delivery.",
      "Real: WorkspaceScreen and Destination on both opens, the bundled Setup, Agents in channels and People in channels code, Chromium layout, Tab order and focus. Keyboard section uses only Tab, Space and Enter presses: no focus(), scrolling or locator actions; screenshots are taken after the assertions.",
      "Negative controls (not in this file): wrong Open destination, wrong agent, an inert Send and a daemon that drops the owner message each fail the first-chat proof.",
      "Gaps: no live relay, daemon, provider, account or Paseo host was used; the host chrome is a stand-in and its checkbox is native, not Paseo's switch; WebKit/Firefox and screen readers were not run.",
    ],
    evidence,
  }, null, 2) + "\n");
});
