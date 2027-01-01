import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";
import { createCatchupStore } from "./channels/server/catchup.mjs";

// Offline browser validation for CatchupBoardScreen (`channels/client/catchup-board.tsx`).
// Bundles the REAL CatchupBoardScreen with React DOM + CSS-mapped React Native primitives
// and backs its RPCs with the REAL `createCatchupStore` against a temporary state file.
//
// Harness limits:
// - Runs headless Chromium over a local in-page React DOM shell (no live Paseo Electron/mobile
//   app chrome, no live Buzz relay, no cross-plugin navigation host).
// - Exercises rendered desktop (1280x800) and phone (390x844, touch) widths, computed layout
//   geometry (4-column grid, zero horizontal overflow, >=44px touch targets), keyboard Tab/Space/Enter,
//   touch tap, persona grouping, real-store check/resurface/reopen/reload, and unavailable
//   Engineering fallback (`orderUp: null` and `reachable: true, summary: null`).
//
// Requires PASEO_TEST_PREFIX (with esbuild, react, react-dom, zod, and @getpaseo/plugin —
// e.g. a stock Paseo prefix or an isolated prefix containing all five; `channels/shared/contracts.ts`
// imports `zod` and `@getpaseo/plugin` directly while this harness shims host UI subpaths) and
// PASEO_PHONE_PLAYWRIGHT (path to playwright-core). Optional PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH
// overrides the browser binary.

const REQUIRED_PREFIX_PACKAGES = Object.freeze([
  "esbuild",
  "react",
  "react-dom",
  "zod",
  "@getpaseo/plugin",
]);
const prefix = process.env.PASEO_TEST_PREFIX;
const playwrightPath = process.env.PASEO_PHONE_PLAYWRIGHT;
const evidenceDir = process.env.PASEO_BOARD_EVIDENCE;
const skip =
  !prefix || !playwrightPath
    ? `Set PASEO_TEST_PREFIX (with ${REQUIRED_PREFIX_PACKAGES.join(", ")}) and PASEO_PHONE_PLAYWRIGHT to run browser validation`
    : false;

const here = (rel) => fileURLToPath(new URL(rel, import.meta.url));
const root = await mkdtemp(join(tmpdir(), "gk-catchup-browser-"));
after(() => rm(root, { recursive: true, force: true }));

const hex = (n) => n.toString(16).padStart(64, "0");
const OWNER = hex(0xa);
const ADA_PUBKEY = hex(0x101);
const MAYA_PUBKEY = hex(0x102);
const FORGE_PUBKEY = hex(0x103);
const ALICE_PUBKEY = hex(0x104);
const ROOT_ADA_READY = hex(1);
const ROOT_OPS_ACTIVE = hex(2);
const ROOT_MAYA_NEEDS = hex(3);
const ROOT_MAYA_DONE = hex(4);
const ROOT_FORGE_READY = hex(5);
const CH_OPS = "11111111-1111-4111-8111-111111111111";
const CH_COMMS = "22222222-2222-4222-8222-222222222222";
const CH_ENG = "33333333-3333-4333-8333-333333333333";
// Pinned midday local time so fixtures never flake near local midnight.
const NOW_MS = new Date(2026, 5, 15, 12, 0, 0).getTime();
const NOW_SECS = Math.floor(NOW_MS / 1000);

function makeBaseActivity({
  adaAt = NOW_SECS - 300,
  adaSummary = "Vendor renewal checklist ready for sign-off",
  forgeAt = NOW_SECS - 180,
  forgeSummary = "API rate-limit telemetry shipped to staging",
  mayaAt = NOW_SECS - 600,
  doneAt = NOW_SECS - 900,
} = {}) {
  return {
    status: "live",
    marker: { epoch: "ep-1", sequence: 1 },
    refreshedAt: NOW_MS,
    error: null,
    viewer: OWNER,
    channels: [
      {
        directory: "ops-triage",
        path: "/workspaces/ops-triage",
        channel: CH_OPS,
        name: "ops-triage",
        canPost: true,
        people: ["You", "Ada"],
        threads: [
          {
            root: ROOT_ADA_READY,
            messages: 3,
            people: ["You", "Ada"],
            starter: { pubkey: OWNER, name: "You" },
            participants: [{ pubkey: OWNER, name: "You" }],
            openable: true,
            lastAt: adaAt,
            lastAuthor: ADA_PUBKEY,
            lastPreview: adaSummary,
            rootPreview: "Q3 vendor renewal checklist",
            agents: [
              {
                pubkey: ADA_PUBKEY,
                name: "Ada",
                owner: { pubkey: OWNER, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: adaAt,
                text: adaSummary,
              },
            ],
          },
          {
            root: ROOT_OPS_ACTIVE,
            messages: 2,
            people: ["You", "Ada"],
            starter: { pubkey: OWNER, name: "You" },
            participants: [{ pubkey: OWNER, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 45,
            lastAuthor: ADA_PUBKEY,
            lastPreview: "Reconciling April payroll rows...",
            rootPreview: "Payroll export audit",
            agents: [
              {
                pubkey: ADA_PUBKEY,
                name: "Ada",
                owner: { pubkey: OWNER, name: "You" },
                state: "working",
                reason: "",
                source: "summary",
                at: NOW_SECS - 45,
                text: "Reconciling April payroll rows...",
              },
            ],
          },
        ],
      },
      {
        directory: "comms-launch",
        path: "/workspaces/comms-launch",
        channel: CH_COMMS,
        name: "comms-launch",
        canPost: true,
        people: ["You", "Maya", "Alice"],
        threads: [
          {
            root: ROOT_MAYA_NEEDS,
            messages: 4,
            people: ["You", "Maya"],
            starter: { pubkey: OWNER, name: "You" },
            participants: [{ pubkey: OWNER, name: "You" }],
            openable: true,
            lastAt: mayaAt,
            lastAuthor: MAYA_PUBKEY,
            lastPreview: "Need your sign-off on paragraph 2 before noon",
            rootPreview: "Customer launch note approval",
            agents: [
              {
                pubkey: MAYA_PUBKEY,
                name: "Maya",
                owner: { pubkey: OWNER, name: "You" },
                state: "needs-you",
                reason: "",
                source: "summary",
                at: mayaAt,
                text: "Need your sign-off on paragraph 2 before noon",
              },
            ],
          },
          {
            root: ROOT_MAYA_DONE,
            messages: 1,
            people: ["You", "Alice"],
            starter: { pubkey: ALICE_PUBKEY, name: "Alice" },
            participants: [{ pubkey: OWNER, name: "You" }],
            openable: true,
            lastAt: doneAt,
            lastAuthor: OWNER,
            lastPreview: "Published final partner FAQ draft",
            rootPreview: "Partner FAQ wording",
            agents: [],
          },
        ],
      },
      {
        directory: "eng-api",
        path: "/workspaces/eng-api",
        channel: CH_ENG,
        name: "eng-api",
        canPost: true,
        people: ["You", "Forge"],
        threads: [
          {
            root: ROOT_FORGE_READY,
            messages: 5,
            people: ["You", "Forge"],
            starter: { pubkey: OWNER, name: "You" },
            participants: [{ pubkey: OWNER, name: "You" }],
            openable: true,
            lastAt: forgeAt,
            lastAuthor: FORGE_PUBKEY,
            lastPreview: forgeSummary,
            rootPreview: "Staging rate-limit telemetry",
            agents: [
              {
                pubkey: FORGE_PUBKEY,
                name: "Forge",
                owner: { pubkey: OWNER, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: forgeAt,
                text: forgeSummary,
              },
            ],
          },
        ],
      },
    ],
  };
}

function makeBaseInbox() {
  return {
    status: "live",
    error: null,
    supported: true,
    items: [
      {
        id: "ev-maya-1",
        channel: CH_COMMS,
        root: ROOT_MAYA_NEEDS,
        author: MAYA_PUBKEY,
        authorName: "Maya",
        preview: "please approve launch note paragraph 2",
        createdAt: NOW_SECS - 600,
        read: false,
      },
    ],
  };
}

const rnShim = `
import React from "react";

function flattenStyle(style, extra) {
  if (!style) return extra ?? {};
  const list = Array.isArray(style) ? style : [style];
  const merged = {};
  for (const item of list) {
    if (item && typeof item === "object") Object.assign(merged, item);
  }
  const out = { boxSizing: "border-box" };
  for (const [k, v] of Object.entries(merged)) {
    if (v === undefined || v === null) continue;
    if (k === "paddingHorizontal") {
      out.paddingLeft = v;
      out.paddingRight = v;
    } else if (k === "paddingVertical") {
      out.paddingTop = v;
      out.paddingBottom = v;
    } else if (k === "marginHorizontal") {
      out.marginLeft = v;
      out.marginRight = v;
    } else if (k === "marginVertical") {
      out.marginTop = v;
      out.marginBottom = v;
    } else if (k === "fontVariant") {
      if (Array.isArray(v) && v.includes("tabular-nums")) out.fontVariantNumeric = "tabular-nums";
    } else if (k === "borderWidth") {
      out.borderStyle = "solid";
      out.borderWidth = v;
    } else if (k === "borderLeftWidth") {
      out.borderLeftStyle = "solid";
      out.borderLeftWidth = v;
    } else if (k === "borderBottomWidth") {
      out.borderBottomStyle = "solid";
      out.borderBottomWidth = v;
    } else if (k === "lineHeight" && typeof v === "number") {
      out.lineHeight = v + "px";
    } else {
      out[k] = v;
    }
  }
  return extra ? { ...extra, ...out } : out;
}

function mapRole(role) {
  if (role === "header") return "heading";
  return role;
}

export function View({ children, style, testID, accessibilityRole, accessibilityLabel, ...rest }) {
  return (
    <div
      data-testid={testID}
      role={mapRole(accessibilityRole)}
      aria-label={accessibilityLabel}
      style={flattenStyle(style, { display: "flex", flexDirection: "column", minWidth: 0 })}
    >
      {children}
    </div>
  );
}

export function ScrollView({ children, style, contentContainerStyle, testID }) {
  return (
    <div
      data-testid={testID}
      style={flattenStyle(style, {
        display: "flex",
        flexDirection: "column",
        overflowY: "auto",
        overflowX: "hidden",
        width: "100%",
        minHeight: "100vh",
      })}
    >
      <div style={flattenStyle(contentContainerStyle, { display: "flex", flexDirection: "column", width: "100%" })}>
        {children}
      </div>
    </div>
  );
}

export function Text({ children, style, testID, accessibilityRole, accessibilityLabel, accessible, numberOfLines }) {
  const clamp =
    numberOfLines === 1
      ? { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }
      : numberOfLines
        ? {
            overflow: "hidden",
            display: "-webkit-box",
            WebkitLineClamp: numberOfLines,
            WebkitBoxOrient: "vertical",
          }
        : {};
  const role = mapRole(accessibilityRole);
  const Tag = role === "heading" ? "h2" : "span";
  return (
    <Tag
      data-testid={testID}
      role={role === "heading" ? undefined : role}
      aria-label={accessibilityLabel}
      aria-hidden={accessible === false ? "true" : undefined}
      style={flattenStyle(style, { margin: 0, display: "block", ...clamp })}
    >
      {children}
    </Tag>
  );
}

export function Pressable({
  children,
  style,
  onPress,
  disabled,
  testID,
  accessibilityRole,
  accessibilityLabel,
  accessibilityState,
}) {
  const [pressed, setPressed] = React.useState(false);
  const resolved = typeof style === "function" ? style({ pressed }) : style;
  const role = accessibilityRole === "button" ? undefined : accessibilityRole;
  return (
    <button
      type="button"
      data-testid={testID}
      role={role}
      aria-label={accessibilityLabel}
      aria-selected={accessibilityState?.selected !== undefined ? String(accessibilityState.selected) : undefined}
      aria-expanded={accessibilityState?.expanded !== undefined ? String(accessibilityState.expanded) : undefined}
      aria-disabled={disabled || accessibilityState?.disabled ? "true" : undefined}
      disabled={!!disabled}
      onMouseDown={() => setPressed(true)}
      onMouseUp={() => setPressed(false)}
      onMouseLeave={() => setPressed(false)}
      onClick={(e) => {
        if (disabled) return;
        e.preventDefault();
        onPress?.();
      }}
      style={flattenStyle(resolved, {
        display: "inline-flex",
        alignItems: "center",
        justifyContent: "center",
        cursor: disabled ? "default" : "pointer",
        font: "inherit",
        background: "transparent",
        border: "none",
        padding: 0,
      })}
    >
      {children}
    </button>
  );
}
`;

const hostClientShim = `
export const openExternalUrl = async (url) => {
  (window.__openedUrls ??= []).push(url);
};
`;

const hostUiShim = `
import React from "react";
export function SidebarRow({ label, active, onPress }) {
  return (
    <button
      type="button"
      data-testid="gk-board-sidebar"
      aria-current={active ? "page" : undefined}
      onClick={onPress}
      style={{
        background: active ? "#222733" : "transparent",
        color: "#f3f5f8",
        border: "1px solid #2d3342",
        borderRadius: 8,
        padding: "8px 12px",
        font: "600 13px/1.2 system-ui, sans-serif",
        cursor: "pointer",
      }}
    >
      {label}
    </button>
  );
}
`;

const entrySource = `
import React, { useSyncExternalStore } from "react";
import { createRoot } from "react-dom/client";
import { contributeCatchupBoard, BOARD_SCREEN } from ${JSON.stringify(here("./channels/client/catchup-board.tsx"))};

const listeners = new Set();
let feed = { activity: null, inbox: null };
const subscribe = (cb) => {
  listeners.add(cb);
  return () => listeners.delete(cb);
};

window.__setFeed = (next) => {
  feed = {
    activity: next.activity !== undefined ? next.activity : feed.activity,
    inbox: next.inbox !== undefined ? next.inbox : feed.inbox,
  };
  for (const cb of listeners) cb();
};

const useActivity = () => useSyncExternalStore(subscribe, () => feed.activity);
const useInbox = () => useSyncExternalStore(subscribe, () => feed.inbox);

const theme = {
  colors: {
    surface0: "#0f1115",
    surface1: "#171a21",
    surface2: "#222733",
    border: "#2d3342",
    foreground: "#f3f5f8",
    foregroundMuted: "#9aa4b2",
    accent: "#4c8dff",
    accentForeground: "#ffffff",
    statusDanger: "#f25c69",
    statusWarning: "#f0ad4e",
    statusSuccess: "#34c77b",
  },
};

const screens = new Map();
const sidebarItems = new Map();
const client = {
  addScreen(spec) {
    screens.set(spec.id, spec);
    return () => screens.delete(spec.id);
  },
  addSidebarHeaderItem(spec) {
    sidebarItems.set(spec.id, spec);
    return () => sidebarItems.delete(spec.id);
  },
  rpc(contract, input) {
    return window.__gkRpc(contract.name, input);
  },
};

function useReviews() {
  const activity = useActivity();
  const linkedBindings = (activity?.channels ?? []).flatMap(({ channel, threads }) =>
    threads.filter(t => [1, 5].includes(parseInt(t.root, 16))).map(({ root, lastAt }) => ({
      channel, root, viewer: activity.viewer, epoch: activity.marker.epoch,
      runId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa" + root.slice(-1),
      state: "succeeded", prUrl: "https://github.com/example/app/pull/" + root.slice(-1),
      // Each fixture update for Ada and Forge includes a distinct head.
      review: { state: "open", merged: false, assignee: activity.viewer, action: "review",
        head: String(lastAt), requestId: "1" },
    })));
  return { linkedBindings, runOpeners: new Map(), runOpenError: null };
}
const stop = contributeCatchupBoard(client, useActivity, useInbox, window.__noFeed ? undefined : useReviews);
const Screen = screens.get(BOARD_SCREEN).Component;
const Sidebar = sidebarItems.get(BOARD_SCREEN).Component;

let root = null;
window.__openedAgents = [];
window.__mountBoard = ({ compact }) => {
  if (root) root.unmount();
  const el = document.getElementById("app");
  root = createRoot(el);
  root.render(
    <div style={{ display: "flex", flexDirection: "column", minHeight: "100vh", background: theme.colors.surface0 }}>
      <nav aria-label="Sidebar" style={{ padding: "6px 12px", borderBottom: "1px solid #2d3342" }}>
        <Sidebar
          openScreen={() => {}}
          currentScreen={{ screenId: BOARD_SCREEN }}
          host={{ id: "host-local", label: "Ghost Kitchen" }}
        />
      </nav>
      <main style={{ flex: 1 }}>
        <Screen
          theme={theme}
          layout={{ compact }}
          navigation={{
            openAgent(dest) {
              if (window.__failOpen) throw new Error("Navigation failed");
              window.__openedAgents.push(dest);
            },
          }}
        />
      </main>
    </div>,
  );
};
window.__unmountBoard = () => {
  if (root) {
    root.unmount();
    root = null;
  }
  stop();
};
`;

function assertBrowserPrefixDeps(prefixDir) {
  const nodeModulesDir = join(prefixDir, "node_modules");
  const requireFromPrefix = createRequire(join(prefixDir, "package.json"));
  const missing = REQUIRED_PREFIX_PACKAGES.filter((pkg) => {
    if (!existsSync(join(nodeModulesDir, ...pkg.split("/")))) return true;
    try {
      requireFromPrefix.resolve(pkg, { paths: [nodeModulesDir] });
      return false;
    } catch {
      return true;
    }
  });
  assert.equal(
    missing.length,
    0,
    `PASEO_TEST_PREFIX (${prefixDir}) is missing required packages: ${missing.join(", ")}. ` +
      `Provide ${REQUIRED_PREFIX_PACKAGES.join(", ")} under PASEO_TEST_PREFIX/node_modules ` +
      `(e.g. a stock Paseo prefix or an isolated prefix with all five packages).`,
  );
  return requireFromPrefix;
}

async function buildBundle() {
  const require = assertBrowserPrefixDeps(prefix);
  const { build } = require("esbuild");
  const outfile = join(root, "catchup-board-browser.js");
  await writeFile(join(root, "rn.jsx"), rnShim);
  await writeFile(join(root, "host-client.js"), hostClientShim);
  await writeFile(join(root, "host-ui.jsx"), hostUiShim);
  await writeFile(join(root, "clock.js"), `export const useNowSecs = () => ${NOW_SECS};`);
  await writeFile(join(root, "entry.tsx"), entrySource);
  await build({
    entryPoints: [join(root, "entry.tsx")],
    outfile,
    bundle: true,
    platform: "browser",
    format: "iife",
    jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")],
    logLevel: "error",
    define: { "process.env.NODE_ENV": '"development"' },
    plugins: [
      {
        name: "gk-browser-shims",
        setup(b) {
          b.onResolve({ filter: /^react-native$/ }, () => ({ path: join(root, "rn.jsx") }));
          b.onResolve({ filter: /^@getpaseo\/plugin\/client$/ }, () => ({ path: join(root, "host-client.js") }));
          b.onResolve({ filter: /^@getpaseo\/plugin\/client\/ui$/ }, () => ({ path: join(root, "host-ui.jsx") }));
          b.onResolve({ filter: /^\.\/clock$/ }, () => ({ path: join(root, "clock.js") }));
        },
      },
    ],
  });
  return outfile;
}

function resolveChromiumBinary(playwright) {
  if (process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH) {
    return process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH;
  }
  const bundled = playwright.chromium.executablePath();
  if (bundled && existsSync(bundled)) return bundled;
  if (existsSync("/run/current-system/sw/bin/chromium")) return "/run/current-system/sw/bin/chromium";
  return undefined;
}

let sharedBrowserPromise = null;
function getSharedBrowser() {
  if (!sharedBrowserPromise) {
    const playwright = createRequire(import.meta.url)(playwrightPath);
    const executablePath = resolveChromiumBinary(playwright);
    sharedBrowserPromise = playwright.chromium.launch({
      executablePath,
      headless: true,
      args: ["--no-sandbox", "--disable-dev-shm-usage"],
    });
  }
  return sharedBrowserPromise;
}

after(async () => {
  if (sharedBrowserPromise) {
    const browser = await sharedBrowserPromise.catch(() => null);
    await browser?.close().catch(() => {});
  }
});

async function createSession({ bundlePath, noFeed = false, viewport, hasTouch = false, initialActivity, initialInbox, initialOrderUpMode = "unavailable" }) {
  const stateDir = await mkdtemp(join(root, "state-"));
  const stateFile = join(stateDir, "buzz-catchup-state.json");

  let liveActivity = initialActivity;
  // "none" -> Order Up unset (non-software host); "malformed" -> 200 `{}` through real readOrderUpSummary probe!
  let orderUpMode = initialOrderUpMode;
  const threadOpens = [];
  const store = createCatchupStore({
    owner: OWNER,
    stateFile,
    currentActivity: () => liveActivity,
    now: () => NOW_MS,
    env: new Proxy(
      {},
      {
        get(_t, prop) {
          if (prop === "ORDER_UP_SERVER_API") {
            return orderUpMode === "none" ? undefined : "http://127.0.0.1:8741";
          }
          return undefined;
        },
      },
    ),
    fetchImpl: async (url, init) => {
      assert.equal(url, "http://127.0.0.1:8741/api/v1/summary");
      assert.equal(init?.redirect, "error");
      if (orderUpMode === "malformed") {
        return { ok: true, text: async () => JSON.stringify({}) };
      }
      return { ok: false, body: { cancel: async () => {} } };
    },
  });

  const browser = await getSharedBrowser();
  const context = await browser.newContext({ viewport, hasTouch, isMobile: hasTouch });
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));

  await page.exposeFunction("__gkRpc", async (name, input) => {
    if (name === "channels.catchup.state") return await store.state();
    if (name === "channels.catchup.check") return await store.check(input);
    if (name === "channels.catchup.uncheck") return await store.uncheck(input);
    if (name === "thread.open") {
      threadOpens.push(input);
      return { agentId: `agent-${input.root}` };
    }
    throw new Error(`Unexpected RPC: ${name}`);
  });

  await page.setContent(
    `<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><style>
      *, *::before, *::after { box-sizing: border-box; }
      html, body { margin: 0; padding: 0; background: #0f1115; color: #f3f5f8; font: 14px/1.4 system-ui, -apple-system, sans-serif; }
      button:focus-visible { outline: 2px solid #4c8dff; outline-offset: 2px; }
    </style></head><body><div id="app"></div></body></html>`,
  );
  await page.evaluate(value => { window.__noFeed = value; }, noFeed);
  await page.addScriptTag({ path: bundlePath });
  await page.evaluate(
    ({ activity, inbox }) => {
      window.__setFeed({ activity, inbox });
    },
    { activity: initialActivity, inbox: initialInbox },
  );

  return {
    browser,
    context,
    page,
    pageErrors,
    threadOpens,
    setServerActivity(next) {
      liveActivity = next;
    },
    setServerOrderUpMode(next) {
      orderUpMode = next;
    },
    async pushClientFeed(patch) {
      await page.evaluate((p) => window.__setFeed(p), patch);
    },
    async mount(compact) {
      await page.evaluate((c) => window.__mountBoard({ compact: c }), compact);
    },
    async close() {
      await page.evaluate(() => window.__unmountBoard?.()).catch(() => {});
      await context.close().catch(() => {});
    },
  };
}

async function inViewport(page, locator) {
  const box = await locator.boundingBox();
  const vp = page.viewportSize();
  assert.ok(box && vp, "control has bounding box and viewport");
  assert.ok(box.width > 0 && box.height > 0, "control has non-zero size");
  assert.ok(box.x >= -1 && box.x + box.width <= vp.width + 1, `control horizontally in viewport: ${JSON.stringify(box)}`);
  assert.ok(box.y >= -1 && box.y + box.height <= vp.height + 1, `control vertically in viewport: ${JSON.stringify(box)}`);
  return box;
}

let sharedBundlePromise = null;
function getBundlePath() {
  if (!sharedBundlePromise) {
    sharedBundlePromise = buildBundle();
  }
  return sharedBundlePromise;
}

test("desktop (1280x800): 4-column swim lanes, keyboard nav, persona grouping, check/resurface, unavailable Engineering", { skip, timeout: 45_000 }, async () => {
  const bundlePath = await getBundlePath();
  const adaAtA = NOW_SECS - 300;
  const forgeAtA = NOW_SECS - 180;
  const baseActivity = makeBaseActivity({ adaAt: adaAtA, forgeAt: forgeAtA });
  const baseInbox = makeBaseInbox();

  const session = await createSession({
    bundlePath,
    viewport: { width: 1280, height: 800 },
    hasTouch: false,
    initialActivity: baseActivity,
    initialInbox: baseInbox,
    initialOrderUpMode: "malformed",
  });

  try {
    const { page } = session;
    await session.mount(false);
    await page.getByRole("heading", { name: "Board", exact: true }).waitFor();
    await page.getByText("Q3 vendor renewal checklist").waitFor();

    // 1. Zero horizontal overflow on 1280px desktop.
    const overflow = await page.evaluate(() => ({
      scrollWidth: document.documentElement.scrollWidth,
      clientWidth: document.documentElement.clientWidth,
    }));
    assert.ok(
      overflow.scrollWidth <= overflow.clientWidth,
      `desktop horizontal overflow: ${JSON.stringify(overflow)}`,
    );

    // 1b. LAB-487: Maya's Needs-you card renders inline sourceOfTruth + typed Show/Ask blocks with a single Open thread button and no ✓ Checked control; non-blocking cards keep absent-block parity.
    assert.equal(await page.getByTestId("gk-catchup-source-of-truth").count(), 1);
    assert.equal(await page.getByTestId("gk-catchup-show-evidence").count(), 1);
    assert.equal(await page.getByTestId("gk-catchup-ask-ask-respond").count(), 1);
    assert.equal(
      await page.getByRole("button", { name: "Open thread for Customer launch note approval" }).count(),
      1,
      "Ask block must not duplicate Row-5 Open thread button on desktop",
    );
    assert.equal(
      await page.getByRole("button", { name: "Mark Customer launch note approval checked" }).count(),
      0,
      "blocking card must never render ✓ Checked",
    );

    // 2. Verify 4 columns sit side-by-side in the first channel lane.
    const colRects = await page.evaluate(() => {
      const wanted = ["NEEDS YOU", "IN PROGRESS", "READY TO CHECK", "DONE TODAY"];
      const headings = [...document.querySelectorAll("h2")];
      return wanted.map((name) => {
        const el = headings.find((h) => h.textContent?.trim() === name);
        if (!el) return null;
        const r = el.getBoundingClientRect();
        return { name, left: r.left, right: r.right, top: r.top };
      });
    });
    assert.ok(colRects.every(Boolean), `missing desktop column heading: ${JSON.stringify(colRects)}`);
    for (let i = 1; i < colRects.length; i += 1) {
      assert.ok(
        Math.abs(colRects[i].top - colRects[0].top) <= 3,
        `columns not aligned horizontally: ${JSON.stringify(colRects)}`,
      );
      assert.ok(
        colRects[i].left > colRects[i - 1].right,
        `columns overlap or misordered: ${JSON.stringify(colRects)}`,
      );
    }

    // 3. Keyboard navigation: Tab through controls to "By persona" and activate with Space.
    const byPersonaBtn = page.getByRole("button", { name: "By persona", exact: true });
    await page.keyboard.press("Tab");
    let focusedPersona = false;
    for (let step = 0; step < 12; step += 1) {
      const activeLabel = await page.evaluate(() => document.activeElement?.getAttribute("aria-label") || document.activeElement?.textContent?.trim());
      if (activeLabel === "By persona") {
        focusedPersona = true;
        break;
      }
      await page.keyboard.press("Tab");
    }
    assert.equal(focusedPersona, true, "Tab reaches 'By persona' button");
    await page.keyboard.press("Space");
    assert.equal(await byPersonaBtn.getAttribute("aria-selected"), "true");
    assert.equal(
      await page.evaluate(() => document.activeElement?.getAttribute("aria-label")),
      "By persona",
      "focus remains on By persona after Space activation",
    );
    await inViewport(page, byPersonaBtn);
    await page.getByRole("heading", { name: "Ada", exact: true }).waitFor();
    await page.getByRole("heading", { name: "Forge", exact: true }).waitFor();
    await page.getByRole("heading", { name: "Maya", exact: true }).waitFor();

    if (evidenceDir) {
      await mkdir(evidenceDir, { recursive: true });
      await page.screenshot({ path: join(evidenceDir, "desktop-persona.png") });
    }

    // 4. Keyboard activation of unavailable Engineering fallback (`reachable: true, summary: null`).
    const engBtn = page.getByRole("button", { name: /Engineering/ });
    await engBtn.focus();
    await page.keyboard.press("Enter");
    assert.equal(await engBtn.getAttribute("aria-expanded"), "true");
    const drilldown = page.getByTestId("gk-engineering-drilldown");
    await drilldown.waitFor();
    await inViewport(page, drilldown);
    const drillText = await drilldown.innerText();
    assert.match(drillText, /Engineering summary unavailable/i);
    assert.match(drillText, /Open order up from the Paseo sidebar/i);
    assert.doesNotMatch(drillText, /0 engineering items|healthy|all clear/i);

    // 5. Needs-you card (Maya unread mention) cannot be checked off.
    assert.equal(await page.getByRole("button", { name: "Mark Customer launch note approval checked" }).count(), 0);

    // 6. Stale-render watermark race on Forge's card:
    //    Server advances Forge from forgeAtA -> forgeAtB BEFORE user presses Enter on ✓ Checked.
    const forgeAtB = forgeAtA + 90;
    const activityWithNewForge = makeBaseActivity({
      adaAt: adaAtA,
      forgeAt: forgeAtB,
      forgeSummary: "Follow-up alert: staging p99 spiked after rollout",
    });
    session.setServerActivity(activityWithNewForge);

    const checkForgeBtn = page.getByRole("button", { name: "Mark Staging rate-limit telemetry checked" });
    await checkForgeBtn.focus();
    await page.keyboard.press("Enter");
    // Optimistically checked at A -> Reopen appears.
    await page.getByRole("button", { name: "Move Staging rate-limit telemetry back to Ready to check" }).waitFor();

    // Now client receives server update B and remounts: Forge MUST resurface into Ready to check!
    await session.pushClientFeed({ activity: activityWithNewForge });
    await session.mount(false);
    await page.getByText("Follow-up alert: staging p99 spiked after rollout").waitFor();
    await page.getByRole("button", { name: "Mark Staging rate-limit telemetry checked" }).waitFor();

    // 7. Normal check on Ada's card persists across remount, then resurfaces on a newer reply, then Reopen works.
    await page.getByRole("button", { name: "Mark Q3 vendor renewal checklist checked" }).click();
    await page.getByRole("button", { name: "Move Q3 vendor renewal checklist back to Ready to check" }).waitFor();
    await session.mount(false);
    await page.getByRole("button", { name: "Move Q3 vendor renewal checklist back to Ready to check" }).waitFor();

    // Post-check new reply on Ada's thread -> resurfaces into Ready to check with unseen indicator.
    const adaAtNew = adaAtA + 200;
    const activityWithNewAda = makeBaseActivity({
      adaAt: adaAtNew,
      adaSummary: "Legal updated clause 4; needs quick second look",
      forgeAt: forgeAtB,
      forgeSummary: "Follow-up alert: staging p99 spiked after rollout",
    });
    session.setServerActivity(activityWithNewAda);
    await session.pushClientFeed({ activity: activityWithNewAda });
    await page.getByText("Legal updated clause 4; needs quick second look").waitFor();
    await page.getByRole("button", { name: "Mark Q3 vendor renewal checklist checked" }).waitFor();

    // Check at adaAtNew, then Reopen -> returns to Ready to check across remount and keeps sidebar in sync.
    await page.getByRole("button", { name: "Mark Q3 vendor renewal checklist checked" }).click();
    const reopenAda = page.getByRole("button", { name: "Move Q3 vendor renewal checklist back to Ready to check" });
    await reopenAda.waitFor();
    await page.waitForFunction(() => document.querySelector('[data-testid="gk-board-sidebar"]')?.textContent?.includes("1 ready"));
    await reopenAda.click();
    await page.getByRole("button", { name: "Mark Q3 vendor renewal checklist checked" }).waitFor();
    await page.waitForFunction(() => document.querySelector('[data-testid="gk-board-sidebar"]')?.textContent?.includes("2 ready"));
    await session.mount(false);
    await page.getByRole("button", { name: "Mark Q3 vendor renewal checklist checked" }).waitFor();

    assert.deepEqual(session.pageErrors, [], `unexpected page errors: ${session.pageErrors.join("; ")}`);
  } finally {
    await session.close();
  }
});

test("phone (390x844, touch): >=44px tap targets, zero overflow, persona grouping, touch check/resurface, Order Up fallbacks", { skip, timeout: 45_000 }, async () => {
  const bundlePath = await getBundlePath();
  const adaAtA = NOW_SECS - 300;
  const baseActivity = makeBaseActivity({ adaAt: adaAtA });
  const baseInbox = makeBaseInbox();

  const session = await createSession({
    bundlePath,
    viewport: { width: 390, height: 844 },
    hasTouch: true,
    initialActivity: baseActivity,
    initialInbox: baseInbox,
    initialOrderUpMode: "none", // Pure non-software Ghost Kitchen mode first.
  });

  try {
    const { page } = session;
    await session.mount(true);
    await page.getByRole("heading", { name: "Board", exact: true }).waitFor();
    await page.getByRole("tab", { name: /^Catch up,/ }).waitFor();

    // 1. Non-software host (`orderUp: null`): Engineering toggle is absent.
    assert.equal(await page.getByRole("button", { name: /Engineering/ }).count(), 0);

    // 2. Zero horizontal overflow on true 390px CSS layout viewport (no mobile 980px scale-down).
    const overflow = await page.evaluate(() => ({
      innerWidth: window.innerWidth,
      scrollWidth: document.documentElement.scrollWidth,
      clientWidth: document.documentElement.clientWidth,
    }));
    assert.equal(overflow.innerWidth, 390, `phone layout viewport must be 390px: ${JSON.stringify(overflow)}`);
    assert.ok(
      overflow.scrollWidth <= overflow.clientWidth,
      `phone horizontal overflow: ${JSON.stringify(overflow)}`,
    );

    // 3. Every interactive control inside <main> meets >=44px touch target height and width.
    const smallButtons = await page.evaluate(() => {
      return [...document.querySelectorAll("main button")]
        .map((btn) => {
          const r = btn.getBoundingClientRect();
          return {
            label: btn.getAttribute("aria-label") || btn.textContent?.trim(),
            width: Math.round(r.width),
            height: Math.round(r.height),
          };
        })
        .filter((b) => b.width < 44 || b.height < 44);
    });
    assert.deepEqual(smallButtons, [], `phone controls smaller than 44x44: ${JSON.stringify(smallButtons)}`);

    // 4. Touch interaction: switch grouping to By persona.
    const byPersona = page.getByRole("button", { name: "By persona", exact: true });
    await byPersona.tap();
    assert.equal(await byPersona.getAttribute("aria-selected"), "true");
    await page.getByRole("heading", { name: "Ada", exact: true }).waitFor();

    if (evidenceDir) {
      await mkdir(evidenceDir, { recursive: true });
      await page.screenshot({ path: join(evidenceDir, "phone-catchup-persona.png") });
    }

    // 5. Touch filter to Check -> tap ✓ Checked on Ada -> switch to Done -> resurface on newer reply.
    const checkTab = page.getByRole("tab", { name: /^Check,/ });
    await checkTab.tap();
    assert.equal(await checkTab.getAttribute("aria-selected"), "true");
    await page.getByRole("button", { name: "Mark Q3 vendor renewal checklist checked" }).tap();

    const doneTab = page.getByRole("tab", { name: /^Done,/ });
    await doneTab.tap();
    await page.getByText("Q3 vendor renewal checklist").waitFor();

    const adaAtNew = adaAtA + 180;
    const updatedActivity = makeBaseActivity({
      adaAt: adaAtNew,
      adaSummary: "Finance added final invoice PDF",
    });
    session.setServerActivity(updatedActivity);
    await session.pushClientFeed({ activity: updatedActivity });
    await checkTab.tap();
    await page.getByText("Finance added final invoice PDF").waitFor();
    await page.getByRole("button", { name: "Mark Q3 vendor renewal checklist checked" }).waitFor();

    // 6. Touch Open thread on Needs you -> calls channels.thread.open + navigation.openAgent.
    await page.getByRole("tab", { name: /^Needs you,/ }).tap();
    assert.equal(await page.getByTestId("gk-catchup-source-of-truth").count(), 1);
    assert.equal(await page.getByTestId("gk-catchup-ask-ask-respond").count(), 1);
    assert.equal(
      await page.getByRole("button", { name: "Open thread for Customer launch note approval" }).count(),
      1,
      "Ask block must not duplicate Row-5 Open thread button on phone",
    );
    const needsYouOverflow = await page.evaluate(() => ({
      scrollWidth: document.documentElement.scrollWidth,
      clientWidth: document.documentElement.clientWidth,
    }));
    assert.ok(
      needsYouOverflow.scrollWidth <= needsYouOverflow.clientWidth,
      `phone horizontal overflow on Needs you blocks: ${JSON.stringify(needsYouOverflow)}`,
    );
    const needsYouSmallButtons = await page.evaluate(() => {
      return [...document.querySelectorAll("main button")]
        .map((btn) => {
          const r = btn.getBoundingClientRect();
          return {
            label: btn.getAttribute("aria-label") || btn.textContent?.trim(),
            width: Math.round(r.width),
            height: Math.round(r.height),
          };
        })
        .filter((b) => b.width < 44 || b.height < 44);
    });
    assert.deepEqual(needsYouSmallButtons, [], `phone Needs-you controls <44x44: ${JSON.stringify(needsYouSmallButtons)}`);
    await page.getByRole("button", { name: "Open thread for Customer launch note approval" }).tap();
    await page.waitForFunction(() => (window.__openedAgents?.length ?? 0) >= 1);
    assert.deepEqual(session.threadOpens, [{ channel: CH_COMMS, root: ROOT_MAYA_NEEDS }]);
    assert.deepEqual(await page.evaluate(() => window.__openedAgents), [{ agentId: `agent-${ROOT_MAYA_NEEDS}` }]);

    // 7. Unavailable Engineering fallback on phone via real readOrderUpSummary probe (`200 OK {}` -> summary: null).
    session.setServerOrderUpMode("malformed");
    await session.mount(true);
    const engBtn = page.getByRole("button", { name: /Engineering/ });
    await engBtn.waitFor();
    await engBtn.tap();
    const drilldown = page.getByTestId("gk-engineering-drilldown");
    await drilldown.waitFor();
    const drillText = await drilldown.innerText();
    assert.match(drillText, /Engineering summary unavailable/i);
    assert.match(drillText, /Open order up from the Paseo sidebar/i);
    assert.doesNotMatch(drillText, /0 engineering items|healthy|all clear/i);

    const phoneOverflowAfter = await page.evaluate(() => ({
      scrollWidth: document.documentElement.scrollWidth,
      clientWidth: document.documentElement.clientWidth,
    }));
    assert.ok(
      phoneOverflowAfter.scrollWidth <= phoneOverflowAfter.clientWidth,
      `phone horizontal overflow with Engineering panel open: ${JSON.stringify(phoneOverflowAfter)}`,
    );

    if (evidenceDir) {
      await mkdir(evidenceDir, { recursive: true });
      await page.screenshot({ path: join(evidenceDir, "phone-engineering-unavailable.png") });
    }

    assert.deepEqual(session.pageErrors, [], `unexpected page errors: ${session.pageErrors.join("; ")}`);
  } finally {
    await session.close();
  }
});

for (const compact of [false, true]) {
  test(`default Board without linked runs (${compact ? "phone" : "desktop"})`, { skip }, async () => {
    const activity = makeBaseActivity();
    const channel = activity.channels[0];
    activity.channels = [channel];
    channel.threads.push({
      root: hex(10), openable: true, lastAt: NOW_SECS - 10, messages: 2,
      starter: { pubkey: ALICE_PUBKEY, name: "Alice" }, agents: [],
      viewerMentioned: false, rootPreview: "Team progress", lastPreview: "Finished",
    });
    // The roster facts the activity projection sends with these short previews.
    for (const thread of channel.threads) {
      const allStopped = thread.agents.every((agent) => agent.source === "summary" && agent.state === "stopped");
      thread.agentFacts = {
        complete: true, viewerOwnsAgent: thread.agents.some((agent) => agent.owner?.pubkey === OWNER), allStopped,
        latest: allStopped ? [...thread.agents].sort((a, b) => b.at - a.at)[0] ?? null : null,
        viewerBlocked: null, active: null,
      };
    }
    const session = await createSession({
      bundlePath: await getBundlePath(), noFeed: true, hasTouch: compact,
      viewport: compact ? { width: 390, height: 844 } : { width: 1280, height: 800 },
      initialActivity: activity, initialInbox: { status: "live", items: [] },
    });
    const { page } = session;
    try {
      await session.mount(compact);
      if (compact) await page.getByRole("tab", { name: "Done, 2" }).tap();
      const marker = page.getByText(/New result/);
      await marker.waitFor();
      assert.doesNotMatch(await page.locator("body").innerText(), /ready to check|checked|Team progress/i);
      assert.equal(await page.getByRole("tab", { name: /^Check,/ }).count(), 0);
      const team = page.getByRole("button", { name: "Team activity, 1 thread" });
      assert.equal(await team.getAttribute("aria-expanded"), "false");
      if (evidenceDir) {
        await mkdir(evidenceDir, { recursive: true });
        await page.screenshot({ path: join(evidenceDir, compact ? "phone-default.png" : "desktop-default.png") });
      }
      if (compact) await team.tap();
      else await team.press("Space");
      await page.getByText("Team progress").waitFor();
      assert.equal(await team.getAttribute("aria-expanded"), "true");
      await team.press("Enter");
      await page.getByText("Team progress").waitFor({ state: "hidden" });
      const open = page.getByRole("button", { name: "Open thread for Q3 vendor renewal checklist" });
      await page.evaluate(() => { window.__failOpen = true; });
      await open.click();
      await page.getByText("Navigation failed").waitFor();
      assert.ok(await marker.isVisible());
      await page.evaluate(() => { window.__failOpen = false; });
      await open.click();
      await marker.waitFor({ state: "hidden" });
      assert.equal(await page.getByText(/Checked/).count(), 0);
      assert.deepEqual(session.pageErrors, []);
    } finally {
      await session.close();
    }
  });
}
