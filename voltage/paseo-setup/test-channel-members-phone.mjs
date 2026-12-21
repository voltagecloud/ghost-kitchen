import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

// Phone-viewport check of the hosted Setup "People in channels" section.
// It bundles the real section with the real controller, renders Paseo's host
// UI components as plain wrapping DOM (a disposable fixture, not Paseo's own
// styling), and drives it in headless Chromium at 390x844 against fixture data only. It
// makes no network calls and changes no grants or credentials.
//
// Needs a browser. Set PASEO_PHONE_PLAYWRIGHT to the path of an installed
// playwright-core package (and install chromium-headless-shell for it); otherwise it skips.
// Set PASEO_PHONE_SHOTS to a directory to keep the screenshots.
const prefix = process.env.PASEO_TEST_PREFIX;
const playwrightPath = process.env.PASEO_PHONE_PLAYWRIGHT;
const skip = !playwrightPath && "Set PASEO_PHONE_PLAYWRIGHT to a playwright-core install to run the phone check";
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");

const VIEWPORT = { width: 390, height: 844 };
const root = await mkdtemp(join(tmpdir(), "buzz-channel-members-phone-"));
after(() => rm(root, { recursive: true, force: true }));

const OWNER = "f".repeat(64), AGENT = "1".repeat(64), ALICE = "a".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";
const granted = {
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

const entry = `
import { startChannelMembers, ChannelMembersView } from ${JSON.stringify(join(fileURLToPath(new URL("./client/channel-members.tsx", import.meta.url))))};
const pending = [];
const calls = { read: 0, apply: 0 };
const rpc = {
  read: () => { calls.read++; return new Promise((resolve) => pending.push(resolve)); },
  apply: () => { calls.apply++; return Promise.reject(new Error("a roster check must never write")); },
};
const flat = (node) => Array.isArray(node) ? node.flatMap(flat) : node == null || typeof node === "boolean" ? [] : [node];
function build(node) {
  if (Array.isArray(node)) return node.flatMap(build);
  if (node == null || typeof node === "boolean") return [];
  if (typeof node !== "object") return [document.createTextNode(String(node))];
  if (typeof node.type === "function") return build(node.type(node.props));
  if (node.type === Symbol.for("react.fragment")) return build(node.props.children);
  const p = node.props, name = node.type;
  const el = document.createElement(name === "SettingsAction" ? "div" : "div");
  el.className = name;
  const text = [p.label, p.hint, p.error].filter(Boolean);
  if (name === "SettingsSection") { const h = document.createElement("h2"); h.textContent = p.title; el.append(h); }
  else if (name === "SettingsSelect" || name === "SettingsInput") {
    const l = document.createElement("label"); l.textContent = p.label; el.append(l);
    const c = document.createElement(name === "SettingsSelect" ? "select" : "input");
    for (const o of p.options ?? []) { const op = document.createElement("option"); op.value = o.value; op.textContent = o.label; c.append(op); }
    el.append(c);
    if (p.hint) { const h = document.createElement("p"); h.textContent = p.hint; el.append(h); }
  } else {
    for (const [i, t] of text.entries()) { const t_ = document.createElement("p"); t_.textContent = t; if (i === 2 || (p.error && t === p.error)) t_.className = "err"; el.append(t_); }
  }
  if (name === "SettingsAction") {
    const b = document.createElement("button"); b.textContent = p.actionLabel; b.disabled = !!p.disabled; b.onclick = () => p.onPress(); el.append(b);
  }
  for (const child of build(p.children)) el.append(child);
  return [el];
}
window.phone = {
  calls,
  mount(hosted) {
    const controller = startChannelMembers(rpc, { targetRevision: "t1", blocked: false, job: null });
    const paint = () => { document.getElementById("app").replaceChildren(...build(ChannelMembersView({ snapshot: controller.getSnapshot(), controller, hosted }))); };
    controller.subscribe(paint); paint();
  },
  answer: (value) => pending.shift()(value),
};
`;

const stubs = `export const SettingsAction = "SettingsAction"; export const SettingsCard = "SettingsCard"; export const SettingsInput = "SettingsInput";
export const SettingsRow = "SettingsRow"; export const SettingsSection = "SettingsSection"; export const SettingsSelect = "SettingsSelect";
export function useRpc() { return async () => { throw new Error("unused"); }; }`;

const css = `*{box-sizing:border-box}body{margin:0;font:16px/1.4 sans-serif;padding:12px;width:100%}
h2{font-size:18px}.SettingsCard,.SettingsRow,.SettingsAction,.SettingsSelect,.SettingsInput{padding:8px 0;border-top:1px solid #ccc}
p{margin:4px 0;overflow-wrap:anywhere}.err{color:#b00020}button{min-height:44px;min-width:44px;font-size:16px}select,input{width:100%;min-height:44px;font-size:16px}`;

let page, browser;
async function open() {
  const { build } = createRequire(join(prefix, "package.json"))("esbuild");
  const outfile = join(root, "phone.js");
  await writeFile(join(root, "entry.tsx"), entry);
  await writeFile(join(root, "stubs.js"), stubs);
  await build({
    entryPoints: [join(root, "entry.tsx")], outfile, bundle: true, platform: "browser", format: "iife", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error",
    plugins: [{ name: "host-ui", setup(b) {
      b.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, () => ({ path: join(root, "stubs.js") }));
    } }],
  });
  const playwright = createRequire(import.meta.url)(playwrightPath);
  // Chromium's headless shell runs without a desktop stack; --no-sandbox is for a disposable container only.
  browser = await playwright.chromium.launch({ args: ["--no-sandbox"] });
  page = await browser.newPage({ viewport: VIEWPORT });
  await page.setContent(`<style>${css}</style><div id="app"></div>`);
  await page.addScriptTag({ path: outfile });
}

/** No horizontal scroll, and every text block and control is inside the phone viewport. */
async function fits(label) {
  const report = await page.evaluate(({ width }) => {
    const bad = [];
    for (const el of document.querySelectorAll("#app p, #app button, #app select, #app h2")) {
      const r = el.getBoundingClientRect();
      if (r.width && (r.left < 0 || r.right > width + 0.5)) bad.push(`${el.tagName}:${el.textContent.slice(0, 30)}`);
      if (el.scrollWidth > el.clientWidth + 1) bad.push(`clipped:${el.textContent.slice(0, 30)}`);
    }
    return { bad, scroll: document.documentElement.scrollWidth, innerWidth: window.innerWidth };
  }, VIEWPORT);
  assert.equal(report.innerWidth, VIEWPORT.width);
  assert.ok(report.scroll <= VIEWPORT.width, `${label}: horizontal scroll ${report.scroll}`);
  assert.deepEqual(report.bad, [], `${label}: content outside the viewport`);
  if (process.env.PASEO_PHONE_SHOTS) {
    await mkdir(process.env.PASEO_PHONE_SHOTS, { recursive: true });
    await page.screenshot({ path: join(process.env.PASEO_PHONE_SHOTS, `${label.replace(/\W+/g, "-")}.png`), fullPage: true });
  }
}

/** Refresh can be pressed with a real pointer: scrolled into view and not covered. */
async function refreshReachable() {
  const button = page.getByRole("button", { name: "Refresh" });
  await button.scrollIntoViewIfNeeded();
  assert.equal(await button.isEnabled(), true);
  const box = await button.boundingBox();
  assert.ok(box.x >= 0 && box.x + box.width <= VIEWPORT.width && box.height >= 44, "Refresh is inside the viewport and tappable");
  assert.equal(await page.evaluate(({ x, y }) => document.elementFromPoint(x, y).tagName, { x: box.x + box.width / 2, y: box.y + box.height / 2 }), "BUTTON");
  return button;
}

test("phone viewport: hosted missing permission fits, then Refresh loads the roster without writing", { skip }, async () => {
  await open();
  try {
    await page.evaluate(() => window.phone.mount(true));
    await page.evaluate(() => window.phone.answer({ unavailable: "permission_missing" }));
    const text = await page.locator("#app").innerText();
    assert.match(text, /does not include Manage channel members/);
    assert.match(text, /Credentials & API keys → Edit enrollment and credentials → Hosted channel permissions → Review permissions/);
    assert.match(text, /Agents in channels\. Manage channel members does not enable it/);
    assert.equal(await page.locator("select").count(), 0, "the roster stays unknown");
    await fits("hosted-permission-missing");
    const refresh = await refreshReachable();
    // The owner grants the permission on their personal host; the fixture now allows the read.
    await refresh.click();
    assert.equal(await page.evaluate(() => window.phone.calls.read), 2);
    await page.evaluate((snapshot) => window.phone.answer({ snapshot, results: null }), granted);
    await page.locator("select").first().waitFor();
    assert.match(await page.locator("#app").innerText(), /enrolled personal host under Manage channels and agents → Agents in channels/);
    await fits("hosted-after-refresh");
    await refreshReachable();
    assert.equal(await page.evaluate(() => window.phone.calls.apply), 0, "no membership, routing or credential write happened");
  } finally { await browser.close(); }
});

test("phone viewport: the personal host view fits and points to its own Agents in channels", { skip }, async () => {
  await open();
  try {
    await page.evaluate(() => window.phone.mount(false));
    await page.evaluate((snapshot) => window.phone.answer({ snapshot, results: null }), { ...granted, acting_as: undefined, permissions: undefined });
    await page.locator("select").first().waitFor({ timeout: 3000 }).catch(async () => { throw new Error(await page.locator("#app").innerText()); });
    const text = await page.locator("#app").innerText();
    assert.doesNotMatch(text, /Review permissions|enrolled personal host/);
    assert.match(text, /Agents in channels/);
    await fits("personal-roster");
    await refreshReachable();
    assert.equal(await page.evaluate(() => window.phone.calls.apply), 0);
  } finally { await browser.close(); }
});
