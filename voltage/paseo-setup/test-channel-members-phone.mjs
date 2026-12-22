import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

// Phone-viewport check of hosted and personal Setup at 390x844. It bundles the
// real Accounts, Routing & personas and People in channels sections with real
// React, and renders Paseo's host UI components as plain React DOM with the
// browser's own text layout: no fixture CSS forces wrapping or button size.
// The fixture is a disposable in-memory rpc. It validates every reply with the
// real contracts, never touches a network, grant or credential, and records
// every call that is not a read so the test can assert there were none.
//
// Needs a browser. Set PASEO_PHONE_PLAYWRIGHT to an installed playwright-core
// (with chromium-headless-shell); otherwise it skips. The prefix needs react-dom.
// Set PASEO_PHONE_SHOTS to a directory to keep screenshots.
const prefix = process.env.PASEO_TEST_PREFIX;
const playwrightPath = process.env.PASEO_PHONE_PLAYWRIGHT;
const skip = !playwrightPath && "Set PASEO_PHONE_PLAYWRIGHT to a playwright-core install to run the phone check";
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");

const VIEWPORT = { width: 390, height: 844 };
const root = await mkdtemp(join(tmpdir(), "buzz-setup-phone-"));
after(() => rm(root, { recursive: true, force: true }));
const here = (path) => fileURLToPath(new URL(path, import.meta.url));

const OWNER = "f".repeat(64), AGENT = "1".repeat(64), ALICE = "a".repeat(64), SCOUT = "d1".repeat(32), HELPER = "e2".repeat(32);
const TEAM = "11111111-1111-4111-8111-111111111111";
const roster = {
  owner: OWNER, acting_as: "gateway", permissions: ["channel-members"],
  community_known: true, guest_assignment: false, warnings: [],
  channels: [{ channel_id: TEAM, name: "team", type: "stream", private: true, role: "admin", archived: false, agent_allowlists: null, members: [
    { pubkey: OWNER, role: "admin" }, { pubkey: ALICE, role: "member" }, { pubkey: AGENT, role: "member" },
  ], shared_agents: [AGENT] }],
  identities: [
    { pubkey: OWNER, class: "self", name: "Taylor", community: true },
    { pubkey: ALICE, class: "person", name: "Alice", community: true },
    { pubkey: AGENT, class: "own_agent", name: "Scout", owner: OWNER },
  ],
};
// Seeded accounts and routes: no subscription is ready and both agents use the Developer profile.
const accounts = { enabled: true, revision: "4", accounts: [{ id: `wa_${"b".repeat(26)}`, provider: "claude", alias: "Work Claude", org: null, status: "pending" }] };
const routes = {
  default: "auto", default_revision: "", workers_truncated: false,
  workers: [
    { agent: SCOUT, name: "Scout", revision: "9", setting: "off", uses: "developer", accounts: [], reason: "worker_off", review: false },
    { agent: HELPER, name: "Helper", revision: "3", setting: "default", uses: "developer", accounts: [], reason: "cleared_list", review: true },
  ],
};

const hostUi = `import React from "react";
export const SettingsSwitch = ({ label, value, onValueChange, ...props }) => <label className="row"><Text label={label} {...props} /><input type="checkbox" checked={value} onChange={event => onValueChange(event.target.checked)} /></label>;
export const TextInput = () => null;
export const SettingsSection = ({ title, children }) => <section><h2>{title}</h2>{children}</section>;
export const SettingsCard = ({ children }) => <div className="card">{children}</div>;
const Text = ({ label, hint, error }) => <div className="text"><div>{label}</div>{hint && <div className="hint">{hint}</div>}{error && <div className="error">{error}</div>}</div>;
export const SettingsRow = ({ children, ...props }) => <div className="row"><Text {...props} />{children}</div>;
export const SettingsAction = ({ actionLabel, onPress, disabled, ...props }) => <div className="row"><Text {...props} /><button disabled={disabled} onClick={onPress}>{actionLabel}</button></div>;
export const SettingsSelect = ({ value, options, onValueChange, disabled, ...props }) => <div className="row"><Text {...props} />
  <select aria-label={props.label} value={value} disabled={disabled} onChange={(e) => onValueChange(e.target.value)}>{options.map((o) => <option key={o.value} value={o.value}>{o.label}</option>)}</select></div>;
export const SettingsInput = ({ initialValue, onChangeText, placeholder, disabled, ...props }) => <div className="row"><Text {...props} />
  <input aria-label={props.label} defaultValue={initialValue} placeholder={placeholder} disabled={disabled} onChange={(e) => onChangeText(e.target.value)} /></div>;
export const copyText = async () => {};
export const openExternalUrl = () => {};
export const View = ({ children }) => <div>{children}</div>;
export const Text_ = Text;
export const Pressable = ({ children, onPress, accessibilityLabel }) => <button aria-label={accessibilityLabel} onClick={onPress}>{children}</button>;
`;

const entry = `
import { createRoot } from "react-dom/client";
import { useRpc } from "@getpaseo/plugin/client";
import { HostedWorkAccounts } from ${JSON.stringify(here("./client/hosted-accounts.tsx"))};
import { AutomaticRouting } from ${JSON.stringify(here("./client/automatic-routing.tsx"))};
import { ChannelMembers } from ${JSON.stringify(here("./client/channel-members.tsx"))};
import { Agents } from ${JSON.stringify(here("./client/agents.tsx"))};
import { ChannelAgents } from ${JSON.stringify(here("./client/channel-agents.tsx"))};
import { firstChatStep } from ${JSON.stringify(here("./client/first-chat.ts"))};
const fixture = globalThis.__fixture = { reads: [], writes: [], unavailable: "permission_missing", granted: false, roster: null, accounts: null, routes: null };
const replies = {
  "setup.agents.read": () => ({ list: { owner: fixture.roster.owner, agents: [], warnings: [] }, pending: null, added: null }),
  "setup.channel-agents.read": () => ({ snapshot: fixture.membership, results: null }),
  "setup.channel-members.read": () => fixture.granted ? { snapshot: fixture.roster, results: null } : { unavailable: fixture.unavailable },
  "setup.work-accounts.list": () => fixture.accounts,
  "setup.work-accounts.routing": () => fixture.routes,
};
globalThis.__useRpc = (contract) => async (input) => {
  const reply = replies[contract.name];
  if (!reply) {
    // A read the fixture does not seed is refused; anything that is not a read is a recorded write.
    if (/\.(read|list|routing|show|roster|status)$/.test(contract.name)) { fixture.reads.push(contract.name); throw new Error("fixture: " + contract.name + " is not seeded"); }
    fixture.writes.push(contract.name); throw new Error("fixture: " + contract.name + " is not a read");
  }
  fixture.reads.push(contract.name);
  return contract.output.parseAsync(structuredClone(reply()));
};
function Setup({ hosted }) {
  return <>
    <HostedWorkAccounts hosted={hosted} targetRevision="t1" disabled={false}>
      {(store, update) => <AutomaticRouting snapshot={store} onRead={update} targetRevision="t1" disabled={false} />}
    </HostedWorkAccounts>
    {fixture.membership && <>
      <Agents targetRevision="t1" channels={fixture.membership.channels} canAdd disabled={false} job={null} />
      <ChannelAgents targetRevision="t1" disabled={false} job={null} />
      <p>{firstChatStep(fixture.prepared).label}</p>
    </>}
    <ChannelMembers hosted={hosted} targetRevision="t1" disabled={false} job={null} />
  </>;
}
globalThis.mountSetup = (hosted) => createRoot(document.getElementById("app")).render(<Setup hosted={hosted} />);
`;
const css = `body{margin:0;padding:12px;font:16px sans-serif}.card{border:1px solid #ccc;border-radius:8px;margin:8px 0}
.row{display:flex;gap:12px;align-items:center;padding:8px 12px;border-top:1px solid #eee}.text{flex:1}.hint{color:#555;font-size:14px}.error{color:#b00020}`;

let page, browser;
async function open() {
  const { build } = createRequire(join(prefix, "package.json"))("esbuild");
  const outfile = join(root, "phone.js");
  await writeFile(join(root, "entry.tsx"), entry);
  await writeFile(join(root, "host-ui.jsx"), hostUi);
  await writeFile(join(root, "rpc.js"), `export const useRpc = (contract) => globalThis.__useRpc(contract);\nexport const openExternalUrl = () => {};`);
  await build({
    entryPoints: [join(root, "entry.tsx")], outfile, bundle: true, platform: "browser", format: "iife", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error", define: { "process.env.NODE_ENV": '"development"' },
    plugins: [{ name: "host", setup(b) {
      b.onResolve({ filter: /^@getpaseo\/plugin\/client$/ }, () => ({ path: join(root, "rpc.js") }));
      b.onResolve({ filter: /^@getpaseo\/plugin\/client\/ui$/ }, () => ({ path: join(root, "host-ui.jsx") }));
      b.onResolve({ filter: /^react-native$/ }, () => ({ path: join(root, "host-ui.jsx") }));
    } }],
  });
  const playwright = createRequire(import.meta.url)(playwrightPath);
  // --no-sandbox is for a disposable container only.
  browser = await playwright.chromium.launch({ args: ["--no-sandbox"] });
  const dir = process.env.PASEO_VIDEO;
  page = await browser.newPage({ viewport: VIEWPORT, recordVideo: dir ? { dir, size: VIEWPORT } : undefined });
  page.setDefaultTimeout(5000);
  await page.setContent(`<style>${css}</style><div id="app"></div>`);
  await page.evaluate(([roster_, accounts_, routes_]) => {
    // The fixture exists after the bundle runs; seed it from the test.
    window.__seed = { roster_, accounts_, routes_ };
  }, [roster, accounts, routes]);
  await page.addScriptTag({ path: outfile });
  await page.evaluate(() => {
    const { roster_, accounts_, routes_ } = window.__seed;
    Object.assign(window.__fixture, { roster: roster_, accounts: accounts_, routes: routes_ });
  });
}

const text = () => page.locator("#app").innerText();
const snapshotRoutes = () => page.evaluate(() => JSON.stringify({ routes: window.__fixture.routes, accounts: window.__fixture.accounts }));
const routingText = async () => (await page.locator("section", { has: page.getByRole("heading", { name: "Routing & personas" }) }).innerText());

/** No horizontal scroll, and no element is wider than the viewport, clipped or off-screen. */
async function fits(label) {
  const report = await page.evaluate(({ width }) => {
    const bad = [];
    for (const el of document.querySelectorAll("#app *")) {
      const r = el.getBoundingClientRect();
      if (!r.width && !r.height) continue;
      if (r.left < -0.5 || r.right > width + 0.5) bad.push(`outside:${el.tagName}:${(el.textContent ?? "").slice(0, 30)}`);
      if (el.clientHeight && el.scrollHeight > el.clientHeight + 1) bad.push(`vertical clipping:${el.tagName}:${el.textContent.slice(0, 30)}`);
      if (el.scrollWidth > el.clientWidth + 1 && el.clientWidth) bad.push(`clipped:${el.tagName}:${(el.textContent ?? "").slice(0, 30)}`);
    }
    return { bad, scroll: document.documentElement.scrollWidth, innerWidth: window.innerWidth, innerHeight: window.innerHeight };
  }, VIEWPORT);
  assert.equal(report.innerWidth, VIEWPORT.width);
  assert.equal(report.innerHeight, VIEWPORT.height);
  assert.ok(report.scroll <= VIEWPORT.width, `${label}: horizontal scroll ${report.scroll}`);
  assert.deepEqual(report.bad, [], `${label}: content outside or clipped`);
  if (process.env.PASEO_PHONE_SHOTS) {
    await mkdir(process.env.PASEO_PHONE_SHOTS, { recursive: true });
    const target = label === "hosted-permission-missing-collapsed"
      ? page.locator("section", { has: page.getByRole("heading", { name: "People in channels", exact: true }) })
      : page;
    await target.screenshot({ path: join(process.env.PASEO_PHONE_SHOTS, `${label.replace(/\W+/g, "-")}.png`), ...(target === page ? { fullPage: true } : {}) });
  }
}

/** Refresh is reachable by a real pointer: scrolled into view, inside the viewport and not covered. */
async function refresh() {
  const button = page.getByRole("button", { name: "Refresh", exact: true });
  await button.scrollIntoViewIfNeeded();
  assert.equal(await button.isEnabled(), true);
  const box = await button.boundingBox();
  assert.ok(box.x >= 0 && box.x + box.width <= VIEWPORT.width, "Refresh is inside the viewport");
  assert.equal(await page.evaluate(({ x, y }) => document.elementFromPoint(x, y)?.tagName, { x: box.x + box.width / 2, y: box.y + box.height / 2 }), "BUTTON");
  return button;
}

const noWrites = async () => {
  const { writes, reads } = await page.evaluate(() => window.__fixture);
  const seeded = ["setup.channel-members.read", "setup.work-accounts.list", "setup.work-accounts.routing", "setup.channel-settings.read"];
  return [...writes, ...reads.filter((name) => !seeded.includes(name))];
};

test("phone viewport: hosted missing permission fits, a grant then a Refresh loads the roster, routing is unchanged", { skip }, async () => {
  await open();
  try {
    await page.evaluate(() => mountSetup(true));
    await page.getByText("does not include Manage channel members").waitFor();
    await page.getByText("Routing & personas").first().waitFor();
    const before = { fixture: await snapshotRoutes(), shown: await routingText() };
    for (const worker of routes.workers) {
      assert.ok(before.shown.includes(`${worker.name}: developer profile`), before.shown);
    }
    let shown = await text();
    assert.match(shown, /No subscriptions ready yet/);
    assert.match(shown, /Developer profile can use model credentials you enroll separately/);
    assert.match(shown, /on your personal host open Ghost Kitchen Setup → Channels and agents → Review permissions/);
    assert.doesNotMatch(shown, /Advanced: the same form|Channel membership puts someone in a channel/, "secondary detail is collapsed");
    assert.match(shown, /Agents in channels\. Manage channel members does not enable it/);
    {
      // Reason, personal-host path and Refresh sit within one phone screen of each other.
      const top = (await page.getByText("Missing permission:").boundingBox()).y;
      const path = (await page.getByText("on your personal host open Ghost Kitchen Setup").boundingBox()).y;
      const refreshAt = (await page.getByRole("button", { name: "Refresh", exact: true }).boundingBox()).y;
      assert.ok(Math.abs(path - top) < VIEWPORT.height && Math.abs(refreshAt - top) < VIEWPORT.height, "remedy and Refresh are together");
      await fits("hosted-permission-missing-collapsed");
      await page.getByRole("button", { name: "Show details", exact: true }).click();
      assert.match(await text(), /Advanced: the same form is under Credentials & API keys → Edit enrollment and credentials → Hosted channel permissions → Review permissions/);
      await page.getByRole("button", { name: "Hide details", exact: true }).click();
    }
    assert.equal(await page.getByLabel("Channel", { exact: true }).count(), 0, "the roster stays unknown");
    assert.match(shown, /Work Claude/, "the Accounts section rendered its seeded account");
    await fits("hosted-permission-missing");
    const button = await refresh();
    // The owner grants the permission on their personal host; the fixture now allows the read.
    await page.evaluate(() => { window.__fixture.granted = true; });
    await button.click();
    await page.getByLabel("Channel", { exact: true }).waitFor();
    shown = await text();
    assert.doesNotMatch(shown, /does not include Manage channel members/);
    assert.match(shown, /enrolled personal host under Manage channels and agents → Agents in channels/);
    await page.getByLabel("Channel", { exact: true }).selectOption(TEAM);
    const agents = page.locator(".card").filter({ hasText: "Agents and gateways in #team" });
    await agents.waitFor();
    assert.match(await agents.innerText(), /enrolled personal host under Manage channels and agents → Agents in channels/);
    assert.match(await agents.innerText(), /Manage channel members does not enable it/);
    assert.match(await agents.innerText(), /Scout/);
    await fits("hosted-after-refresh");
    await refresh();
    assert.deepEqual(await noWrites(), [], "no membership, routing, account or credential write");
    assert.equal(await snapshotRoutes(), before.fixture, "seeded account routes are unchanged");
    assert.equal(await routingText(), before.shown, "the Routing & personas section reads the same");
  } finally { await browser.close(); }
});

test("phone viewport: an expired grant is told apart and Refresh recovers", { skip }, async () => {
  await open();
  try {
    await page.evaluate(() => { window.__fixture.unavailable = "delegation_inactive"; mountSetup(true); });
    await page.getByText("is not a missing permission").waitFor();
    const shown = await text();
    assert.match(shown, /Hosted daemon → Edit enrollment and credentials → Run setup\. Then come back here and press Refresh/);
    assert.doesNotMatch(shown, /Review permissions|Credentials & API keys/);
    await fits("hosted-grant-expired");
    await page.evaluate(() => { window.__fixture.granted = true; });
    await (await refresh()).click();
    await page.getByLabel("Channel", { exact: true }).waitFor();
    assert.doesNotMatch(await text(), /Run setup\. Then come back/);
    await fits("hosted-renewed");
    assert.deepEqual(await noWrites(), []);
  } finally { await browser.close(); }
});

test("phone viewport: the personal host view fits and keeps its own copy and routes", { skip }, async () => {
  await open();
  try {
    await page.evaluate(() => { window.__fixture.granted = true; window.__fixture.roster = { ...window.__fixture.roster, acting_as: undefined, permissions: undefined }; mountSetup(false); });
    await page.getByLabel("Channel", { exact: true }).waitFor();
    const before = await snapshotRoutes();
    const shown = await text();
    assert.doesNotMatch(shown, /Review permissions|enrolled personal host/);
    assert.match(shown, /Agents in channels/);
    assert.match(shown, /No subscriptions ready yet/);
    await fits("personal-roster");
    await refresh();
    assert.deepEqual(await noWrites(), []);
    assert.equal(await snapshotRoutes(), before);
  } finally { await browser.close(); }
});

test("ready account to one agent and one channel, with no writes during review", { skip }, async () => {
  await open();
  const pause = () => process.env.PASEO_VIDEO ? page.waitForTimeout(1400) : Promise.resolve();
  try {
    await page.evaluate(() => {
      const f = window.__fixture;
      const account = f.accounts.accounts[0];
      account.status = "ready";
      f.routes.workers = ["Scout", "Builder", "Helper", "Writer", "Reviewer", "Guide", "Planner"].map((name, i) => ({
        agent: String(i + 1).repeat(64), name, revision: "1", setting: "default", uses: "auto",
        provider: "claude", accounts: [account.id], review: false,
      }));
      const channels = ["team", "ops"].map((name, i) => ({
        name, private: true, solo: true, type: "stream",
        channel_id: i ? "22222222-2222-4222-8222-222222222222" : f.roster.channels[0].channel_id,
      }));
      const agents = f.routes.workers.slice(0, 2).map(({ name, agent }) => ({ name, pubkey: agent, channels: 1 }));
      f.membership = { owner: f.roster.owner, channels, agents, warnings: [], excluded_agents: [], archived_channels: [],
        pairs: agents.map(({ pubkey }, i) => ({ channel_id: channels[i].channel_id, agent: pubkey, member: true, listed: true, shared: false, state: "private" })) };
      f.prepared = { approved: true, enrolled: true, gatewayAdmitted: true, gatewayState: "ready", catalogError: false,
        channelCount: 2, agentCount: 7, hasWorkspaceOnVisibleChannel: true, workspaceReady: true };
      mountSetup(false);
    });
    const button = name => page.getByRole("button", { name, exact: true });
    await button("Edit Planner").waitFor();
    assert.match(await text(), /Ready · Work Claude/);
    await pause();
    await button("Edit Planner").click();
    await page.getByLabel("Level for Planner").selectOption("deep");
    await fits("seven-agent-edit");
    assert.equal(await page.locator('select[aria-label^="Level for"]').count(), 1);
    await button("Save level for Planner").scrollIntoViewIfNeeded();
    await pause();
    await page.getByLabel("Name", { exact: true }).fill("demo-helper");
    await page.getByLabel("Channel for its first start").selectOption(TEAM);
    await page.getByRole("checkbox", { name: /Add to all/ }).uncheck();
    await page.getByRole("checkbox", { name: /Share in the channels/ }).uncheck();
    assert.match(await text(), /Only #team/);
    await pause();
    await button("Review").click();
    await button("Add demo-helper").scrollIntoViewIfNeeded();
    await pause();
    assert.equal(await button("Share all in #ops").count(), 0);
    await button("Share all in #team").click();
    await button("Apply changes").scrollIntoViewIfNeeded();
    assert.match(await text(), /Review 1 pending change/);
    assert.doesNotMatch(await text(), /Builder in #ops/);
    await page.getByText(/Ready: open your workspace/).scrollIntoViewIfNeeded();
    await pause();
    await page.setViewportSize({ width: 1280, height: 900 });
    await button("Save level for Planner").scrollIntoViewIfNeeded();
    assert.equal(await page.getByLabel("Level for Planner").inputValue(), "deep");
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 1280);
    assert.deepEqual(await page.evaluate(() => window.__fixture.writes), []);
  } finally {
    await page.close();
    await browser.close();
  }
});
