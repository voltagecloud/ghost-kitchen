// Client rendering checks for Ghost Kitchen's top-level Catch-up Board
// (desktop 4-column swim lanes + compact phone catch-up feed, personas,
// ✓ Checked optimistic/rollback behavior, and missing-data honesty).
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath } from "node:url";
import { createCatchupStore } from "./channels/server/catchup.mjs";
import { scopedThreadCheckKey } from "./channels/shared/catchup-board.mjs";

const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX to a directory with esbuild, react, react-test-renderer, and zod");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const React = load("react");
const { create, act } = load("react-test-renderer");

const dir = await mkdtemp(join(tmpdir(), "buzz-catchup-client-"));
after(() => rm(dir, { recursive: true, force: true }));
const output = join(dir, "catchup-board.cjs");

const PINNED_NOW_MS = new Date(2026, 5, 15, 12, 0, 0).getTime();
const PINNED_NOW_SECS = Math.floor(PINNED_NOW_MS / 1000);

const host = {
  "react-native":
    'export const ScrollView = "ScrollView", Pressable = "Pressable", Text = "Text", View = "View";' +
    "export const StyleSheet = { create: (styles) => styles };",
  "@getpaseo/plugin/client":
    "export const openExternalUrl = async (url) => { globalThis.__openedUrls.push(url); };",
  "@getpaseo/plugin/client/ui":
    'export const SidebarRow = "SidebarRow", Icon = "Icon";',
  "./clock": `export const useNowSecs = () => ${PINNED_NOW_SECS};`,
};

await build({
  stdin: {
    contents: 'export { contributeCatchupBoard, BOARD_SCREEN } from "./catchup-board.tsx"; export * as contracts from "../shared/contracts";',
    resolveDir: fileURLToPath(new URL("./channels/client/", import.meta.url)),
    loader: "ts",
  },
  outfile: output,
  bundle: true,
  platform: "node",
  format: "cjs",
  jsx: "automatic",
  nodePaths: [join(prefix, "node_modules")],
  plugins: [
    {
      name: "paseo-host",
      setup(b) {
        b.onResolve({ filter: /^react(\/jsx-runtime)?$/ }, ({ path: p }) => ({
          path: load.resolve(p),
          external: true,
        }));
        b.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(\/ui)?|\.\/clock)$/ }, ({ path: p }) => ({
          path: p,
          namespace: "host",
        }));
        b.onLoad({ filter: /.*/, namespace: "host" }, ({ path: p }) => ({ contents: host[p] }));
      },
    },
  ],
});

const { contributeCatchupBoard, BOARD_SCREEN } = load(output);
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
globalThis.__openedUrls = [];
after(() => {
  delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  delete globalThis.__openedUrls;
});

const hex = (n) => n.toString(16).padStart(64, "0");
const viewer = hex(0xa);
const opsChannel = "11111111-1111-4111-8111-111111111111";
const nowMs = PINNED_NOW_MS;
const nowSecs = PINNED_NOW_SECS;

const theme = {
  colors: {
    foreground: "#18181b",
    foregroundMuted: "#52525b",
    border: "#e4e4e7",
    surface0: "#ffffff",
    surface1: "#f4f4f5",
    surface2: "#e4e4e7",
    accent: "#2563eb",
    accentForeground: "#ffffff",
    statusDanger: "#dc2626",
    statusWarning: "#d97706",
    statusSuccess: "#16a34a",
  },
};

function makeActivity() {
  return {
    status: "live",
    marker: { epoch: "ep-1", sequence: 1 },
    refreshedAt: nowMs,
    error: null,
    viewer,
    channels: [
      {
        directory: "ops",
        path: "/workspaces/ops",
        channel: opsChannel,
        name: "ops",
        canPost: true,
        people: ["You"],
        threads: [
          {
            root: hex(1),
            messages: 3,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: nowSecs - 60,
            lastAuthor: hex(101),
            lastPreview: "Option B saves $4k — approve?",
            rootPreview: "Q1 vendor renewal",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                reason: "",
                source: "summary",
                at: nowSecs - 60,
                text: "Option B saves $4k — approve before emailing?",
              },
            ],
          },
          {
            root: hex(2),
            messages: 2,
            people: ["You", "Pointman"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: nowSecs - 180,
            lastAuthor: hex(102),
            lastPreview: "Drafted summary memo.",
            rootPreview: "Board deck memo",
            agents: [
              {
                pubkey: hex(102),
                name: "Pointman",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: nowSecs - 180,
                text: "Drafted 8-slide memo ready for review.",
              },
            ],
          },
        ],
      },
    ],
  };
}

function textContent(node) {
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (!node || typeof node !== "object") return "";
  return (node.children ?? []).map(textContent).join("");
}

function setupPlugin({ rpcHandler }) {
  const screens = new Map();
  const sidebarItems = new Map();
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem(entry) {
      sidebarItems.set(entry.id, entry);
      return () => sidebarItems.delete(entry.id);
    },
    rpc(contract, input) {
      return rpcHandler(contract.name, contract.input.parse(input));
    },
  };
  const actSnap = makeActivity();
  const inboxSnap = { status: "live", error: null, supported: true, items: [] };
  const stop = contributeCatchupBoard(client, () => actSnap, () => inboxSnap);
  return { screens, sidebarItems, stop };
}

test("phone layout renders filter pills with >=44px targets, personas, live sidebar sync, ✓ Checked RPC, and rollback on error", { timeout: 10_000 }, async () => {
  const calls = [];
  let failCheck = false;
  let serverChecked = {};
  const { screens, sidebarItems, stop } = setupPlugin({
    rpcHandler: async (name, input) => {
      calls.push({ name, input });
      if (name === "channels.catchup.state") {
        return { checked: { ...serverChecked }, watermarks: {}, updatedAt: nowMs, orderUp: null };
      }
      if (name === "channels.catchup.check") {
        if (failCheck) throw new Error("Disk read-only");
        const key = `v1:${viewer}:${input.channel}:${input.root}`;
        serverChecked[key] = input.checkedAtMs ?? nowMs;
        return { key, checkedAtMs: serverChecked[key], watermarkId: input.watermarkId ?? null };
      }
      if (name === "channels.catchup.uncheck") {
        const key = `v1:${viewer}:${input.channel}:${input.root}`;
        delete serverChecked[key];
        return { key };
      }
      return {};
    },
  });

  let sideTree = null;
  let tree = null;
  try {
    // 1. Mount Sidebar + Screen together: sidebar syncs live with check, reopen, and reload.
    const Sidebar = sidebarItems.get(BOARD_SCREEN).Component;
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      sideTree = create(React.createElement(Sidebar, { openScreen: () => {}, currentScreen: null, theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" } }));
      tree = create(React.createElement(Screen, { theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" }, navigation: { openAgent: () => {} }, params: {} }));
    });
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you · 1 check");

    const fullText = textContent(tree.toJSON());
    assert.match(fullText, /Forger/);
    assert.match(fullText, /Pointman/);
    assert.match(fullText, /Option B saves \$4k/);
    assert.doesNotMatch(fullText, /Engineering/);

    // Verify all Pressables enforce >= 44px tap target height.
    const pressables = tree.root.findAllByType("Pressable");
    assert.ok(pressables.length >= 6);
    for (const p of pressables) {
      const style = typeof p.props.style === "function" ? p.props.style({ pressed: false }) : p.props.style;
      assert.ok((style?.minHeight ?? 0) >= 44, `Expected minHeight >= 44 on ${p.props.accessibilityLabel}`);
    }

    // Tapping ✓ Checked on Pointman's card updates BOTH screen AND mounted sidebar live!
    const checkBtn = pressables.find((p) => p.props.accessibilityLabel === "Mark Board deck memo checked");
    assert.ok(checkBtn);
    await act(async () => {
      checkBtn.props.onPress();
      await Promise.resolve();
    });
    const checkCall = calls.find((c) => c.name === "channels.catchup.check");
    assert.equal(checkCall?.input.channel, opsChannel);
    assert.equal(checkCall?.input.root, hex(2));
    assert.match(textContent(tree.toJSON()), /Done 1/);
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you");

    // Switch to Done pill and click Reopen -> sidebar immediately reflects `1 check` again!
    const doneTab = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel?.startsWith("Done,"));
    await act(async () => { doneTab.props.onPress(); });
    const reopenBtn = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Move Board deck memo back to Ready to check");
    assert.ok(reopenBtn);
    await act(async () => { await reopenBtn.props.onPress(); });
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you · 1 check");

    // Switch to Catch up + By persona cleanly.
    const catchupTab = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel?.startsWith("Catch up,"));
    await act(async () => { catchupTab.props.onPress(); });
    const personaBtn = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "By persona");
    assert.ok(personaBtn);
    await act(async () => { personaBtn.props.onPress(); });
    assert.match(textContent(tree.toJSON()), /Forger/);

    // 3. Rollback on check RPC failure keeps card in Check and surfaces alert.
    failCheck = true;
    const failBtn = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Mark Board deck memo checked");
    await act(async () => { await failBtn.props.onPress(); });
    const afterFail = textContent(tree.toJSON());
    assert.match(afterFail, /Disk read-only/);
    assert.match(afterFail, /Check 1/);
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you · 1 check");
  } finally {
    if (sideTree) await act(async () => { sideTree.unmount(); });
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("real RPC/store integration: stale render -> new event -> check uses displayed watermark, clock skew clamps, readback persists, and channel revoke/viewer mismatch invalidate", { timeout: 10_000 }, async () => {
  const stateDir = await mkdtemp(join(tmpdir(), "buzz-catchup-e2e-"));
  const stateFile = join(stateDir, "buzz-catchup-state.json");
  const listeners = new Set();
  let clientActivity = makeActivity();
  let serverActivity = structuredClone(clientActivity);
  const useLiveActivity = () =>
    React.useSyncExternalStore(
      (cb) => {
        listeners.add(cb);
        return () => listeners.delete(cb);
      },
      () => clientActivity,
      () => clientActivity,
    );
  const publishClient = (next) => {
    clientActivity = next;
    for (const fn of listeners) fn();
  };

  let clockNowMs = nowMs;
  const store = createCatchupStore({
    owner: viewer,
    currentActivity: () => serverActivity,
    stateFile,
    env: {},
    now: () => clockNowMs,
  });

  let pendingStateRead = Promise.resolve();
  let pendingCheck = Promise.resolve();
  const screens = new Map();
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem() {
      return () => {};
    },
    rpc(contract, input) {
      const parsed = contract.input.parse(input);
      if (contract.name === "channels.catchup.state") {
        pendingStateRead = store.state();
        return pendingStateRead;
      }
      if (contract.name === "channels.catchup.check") {
        pendingCheck = store.check(parsed);
        return pendingCheck;
      }
      if (contract.name === "channels.catchup.uncheck") return store.uncheck(parsed);
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const inboxSnap = { status: "live", error: null, supported: true, items: [] };
  const stop = contributeCatchupBoard(client, useLiveActivity, () => inboxSnap);

  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: true, platform: "ios" },
          params: {},
        }),
      );
    });
    await act(async () => {
      await pendingStateRead;
    });

    // 1. Stale render -> new reply arrives on the server 20s later BEFORE client updates!
    const displayedWatermarkMs = (nowSecs - 180) * 1000;
    const newerEventSecs = nowSecs - 160;
    serverActivity = structuredClone(serverActivity);
    serverActivity.channels[0].threads[1].lastAt = newerEventSecs;
    serverActivity.channels[0].threads[1].lastPreview = "Wait—found a discrepancy in slide 4!";

    // User taps ✓ Checked on the stale rendered card -> client sends displayedWatermarkMs (NOT Date.now()).
    const checkBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Mark Board deck memo checked");
    assert.ok(checkBtn);
    await act(async () => {
      checkBtn.props.onPress();
      await pendingCheck;
    });

    // Server persisted the displayed watermark (NOT the newer unseen event or wall clock).
    const key = scopedThreadCheckKey(viewer, opsChannel, hex(2));
    const afterCheck = await store.state();
    assert.equal(afterCheck.checked[key], displayedWatermarkMs);

    // 2. Client receives the newer activity snapshot -> unseen reply immediately re-surfaces in Ready to check
    //    AND displays the actual newer reply text (not the older agent summary)!
    await act(async () => {
      publishClient(structuredClone(serverActivity));
    });
    const resurfacedText = textContent(tree.toJSON());
    assert.match(resurfacedText, /Check 1/);
    assert.match(resurfacedText, /Board deck memo/);
    assert.match(resurfacedText, /discrepancy in slide 4/);

    // 3. Clock skew / future write over RPC is clamped to observed server activity (never future).
    const skewed = await store.check({
      channel: opsChannel,
      root: hex(2),
      checkedAtMs: clockNowMs + 86_400_000,
    });
    assert.equal(skewed.checkedAtMs, newerEventSecs * 1000);

    // 4. Readback on fresh remount confirms the persisted watermark keeps the checked thread in Done!
    await act(async () => { tree.unmount(); tree = null; });
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: true, platform: "ios" },
          params: {},
        }),
      );
    });
    await act(async () => {
      await pendingStateRead;
    });
    const readbackText = textContent(tree.toJSON());
    assert.match(readbackText, /Check 0/);
    assert.match(readbackText, /Done 1/);

    // 4b. Distinct reply arriving in the EXACT same second (`newerEventSecs`) with a new reply id/message count
    //     resurfaces back into Ready to check even across a fresh remount!
    serverActivity = structuredClone(serverActivity);
    serverActivity.channels[0].threads[1].messages = 4;
    serverActivity.channels[0].threads[1].lastAt = newerEventSecs;
    serverActivity.channels[0].threads[1].lastPreview = "Second same-second correction on slide 4";
    serverActivity.channels[0].threads[1].recentReplies = [
      { id: hex(888), at: newerEventSecs, preview: "Second same-second correction on slide 4" },
    ];
    await act(async () => {
      publishClient(structuredClone(serverActivity));
    });
    await act(async () => { tree.unmount(); tree = null; });
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: true, platform: "ios" },
          params: {},
        }),
      );
    });
    await act(async () => {
      await pendingStateRead;
    });
    const sameSecText = textContent(tree.toJSON());
    assert.match(sameSecText, /Check 1/);
    assert.match(sameSecText, /Second same-second correction on slide 4/);

    // 5. Channel revocation invalidates state readback and rejects further checks/unchecks!
    serverActivity = {
      ...serverActivity,
      channels: [],
    };
    const revokedState = await store.state();
    assert.deepEqual(revokedState.checked, {});
    await assert.rejects(
      () => store.check({ channel: opsChannel, root: hex(2), checkedAtMs: newerEventSecs * 1000 }),
      /not in an authorized channel/,
    );
    await assert.rejects(
      () => store.uncheck({ channel: opsChannel, root: hex(2) }),
      /not in an authorized channel/,
    );

    // 6. Viewer mismatch and stale server snapshot both fail closed!
    serverActivity = {
      ...clientActivity,
      viewer: hex(0xf),
    };
    assert.deepEqual((await store.state()).checked, {});
    await assert.rejects(
      () => store.check({ channel: opsChannel, root: hex(2), checkedAtMs: newerEventSecs * 1000 }),
      /stale, mismatched, or unavailable/,
    );

    serverActivity = {
      ...clientActivity,
      status: "stale",
    };
    assert.deepEqual((await store.state()).checked, {});
    await assert.rejects(
      () => store.check({ channel: opsChannel, root: hex(2), checkedAtMs: newerEventSecs * 1000 }),
      /stale, mismatched, or unavailable/,
    );
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
    await rm(stateDir, { recursive: true, force: true });
  }
});

test("desktop layout renders 4-column swim lanes and Engineering panel never claims healthy on missing summary", { timeout: 10_000 }, async () => {
  const { screens, stop } = setupPlugin({
    rpcHandler: async (name) => {
      if (name === "channels.catchup.state") {
        return {
          checked: {},
          updatedAt: nowMs,
          orderUp: { reachable: true, webUrl: "https://order-up.example/", summary: null },
        };
      }
      return {};
    },
  });

  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(React.createElement(Screen, { theme, host: { id: "h1", label: "host" }, layout: { compact: false, platform: "web" }, params: {} }));
    });
    const text = textContent(tree.toJSON());
    assert.match(text, /NEEDS YOU/);
    assert.match(text, /READY TO CHECK/);
    assert.match(text, /IN PROGRESS/);
    assert.match(text, /DONE TODAY/);
    assert.match(text, /#ops/);

    // Expand Engineering panel with summary: null -> must NOT claim nominal/healthy.
    const engBtn = tree.root.findAllByType("Pressable").find((p) => /Engineering/.test(textContent(p)));
    assert.ok(engBtn);
    await act(async () => { engBtn.props.onPress(); });
    const expanded = textContent(tree.toJSON());
    assert.match(expanded, /Engineering summary unavailable/);
    assert.doesNotMatch(expanded, /nominal|healthy/i);
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

test("deferred RPC concurrency, failed thread.open deferral, honest empty feed states, and live summary probe through UI", { timeout: 10_000 }, async () => {
  // 1. Overlapping check failures on A and B + slow poll fencing (Finding #2) + failed thread.open (Finding #4).
  const twoReadyActivity = makeActivity();
  twoReadyActivity.channels[0].threads[0] = {
    root: hex(1),
    messages: 2,
    people: ["You", "Forger"],
    starter: { pubkey: viewer, name: "You" },
    participants: [{ pubkey: viewer, name: "You" }],
    openable: true,
    lastAt: nowSecs - 90,
    lastAuthor: hex(101),
    lastPreview: "Vendor checklist finished.",
    rootPreview: "Card A",
    agents: [{ pubkey: hex(101), name: "Forger", owner: { pubkey: viewer, name: "You" }, state: "stopped", reason: "", source: "summary", at: nowSecs - 90, text: "Vendor checklist finished." }],
  };
  twoReadyActivity.channels[0].threads[1].rootPreview = "Card B";

  const initialPoll = deferred();
  const retryPoll = deferred();
  const checkA = deferred();
  const checkB = deferred();
  const checkCalls = [];
  let stateCallCount = 0;
  let openMode = "rpc-fail";
  let navShouldThrow = false;
  const keyA = scopedThreadCheckKey(viewer, opsChannel, hex(1));
  const keyB = scopedThreadCheckKey(viewer, opsChannel, hex(2));
  const screens = new Map();
  const sidebarItems = new Map();
  let mode = "overlap-fail";
  const client = {
    addScreen(entry) { screens.set(entry.id, entry); return () => screens.delete(entry.id); },
    addSidebarHeaderItem(entry) { sidebarItems.set(entry.id, entry); return () => sidebarItems.delete(entry.id); },
    rpc(contract, input) {
      const parsed = contract.input.parse(input);
      if (contract.name === "channels.catchup.state") {
        stateCallCount += 1;
        return stateCallCount === 1 ? initialPoll.promise : retryPoll.promise;
      }
      if (contract.name === "channels.catchup.check") {
        checkCalls.push(parsed);
        if (mode === "overlap-fail") return parsed.root === hex(1) ? checkA.promise : checkB.promise;
        return Promise.resolve({ key: scopedThreadCheckKey(viewer, parsed.channel, parsed.root), checkedAtMs: parsed.checkedAtMs ?? nowMs, watermarkId: parsed.watermarkId ?? null });
      }
      if (contract.name === "thread.open") {
        if (openMode === "rpc-fail") return Promise.reject(new Error("Import failed"));
        return Promise.resolve({ agentId: "ag-card-b" });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const stop = contributeCatchupBoard(client, () => twoReadyActivity, () => inboxLive);

  let sideTree = null;
  let tree = null;
  try {
    const Sidebar = sidebarItems.get(BOARD_SCREEN).Component;
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      sideTree = create(React.createElement(Sidebar, { openScreen: () => {}, currentScreen: null, theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" } }));
      tree = create(React.createElement(Screen, { theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" }, navigation: { openAgent: () => { if (navShouldThrow) throw new Error("Navigation crashed"); } }, params: {} }));
    });
    // Before initial catchup.state resolves, sidebar omits unverified `check` count!
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board");

    // Start overlapping checks on Card A and Card B while initialPoll is still in flight.
    const btnA = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Mark Card A checked");
    const btnB = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Mark Card B checked");
    await act(async () => { btnA.props.onPress(); btnB.props.onPress(); });

    // A fails first -> B remains optimistic & busy; then B fails -> NEITHER A nor B stays checked!
    await act(async () => { checkA.reject(new Error("A failed")); await Promise.resolve(); });
    assert.match(textContent(tree.toJSON()), /Check 1/);
    assert.match(textContent(tree.toJSON()), /Done 1/);
    await act(async () => { checkB.reject(new Error("B failed")); await Promise.resolve(); });
    assert.match(textContent(tree.toJSON()), /Check 2/);
    assert.match(textContent(tree.toJSON()), /Done 0/);

    // Early check on Card A while initialPoll is still pending:
    // MUST NOT flip `loaded = true` (sidebar still omits unverified `check` count!).
    mode = "succeed";
    const btnA2 = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Mark Card A checked");
    await act(async () => { btnA2.props.onPress(); await Promise.resolve(); });
    assert.match(textContent(tree.toJSON()), /Done 1/);
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board");

    // Stale initialPoll resolves (carrying only B persisted before A was checked):
    // fenced out so it cannot overwrite A, AND triggers retryPoll because full state wasn't loaded yet!
    await act(async () => {
      initialPoll.resolve({ checked: { [keyB]: (nowSecs - 180) * 1000 }, watermarks: {}, updatedAt: nowMs - 1000, orderUp: null });
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(stateCallCount, 2, "superseded initial poll triggers follow-up full read");
    assert.match(textContent(tree.toJSON()), /Done 1/);

    // Follow-up full read returns BOTH A and B -> both are now Done and loaded becomes true!
    await act(async () => {
      retryPoll.resolve({
        checked: { [keyA]: (nowSecs - 90) * 1000, [keyB]: (nowSecs - 180) * 1000 },
        watermarks: {},
        updatedAt: nowMs,
        orderUp: null,
      });
      await Promise.resolve();
    });
    assert.match(textContent(tree.toJSON()), /Check 0/);
    assert.match(textContent(tree.toJSON()), /Done 2/);
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board");
  } finally {
    if (sideTree) await act(async () => { sideTree.unmount(); });
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }

  // 1b. Failed thread.open RPC AND throwing navigation.openAgent after successful RPC must NEVER call catchup.check!
  const openCheckCalls = [];
  const screensOpen = new Map();
  const clientOpen = {
    addScreen(entry) { screensOpen.set(entry.id, entry); return () => screensOpen.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract, input) {
      if (contract.name === "channels.catchup.state") return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      if (contract.name === "channels.catchup.check") { openCheckCalls.push(input); return Promise.resolve({ key: keyB, checkedAtMs: nowMs, watermarkId: null }); }
      if (contract.name === "thread.open") {
        if (openMode === "rpc-fail") return Promise.reject(new Error("Import failed"));
        return Promise.resolve({ agentId: "ag-card-b" });
      }
      throw new Error(`Unexpected ${contract.name}`);
    },
  };
  const stopOpen = contributeCatchupBoard(clientOpen, () => twoReadyActivity, () => inboxLive);
  let treeOpen = null;
  try {
    const ScreenOpen = screensOpen.get(BOARD_SCREEN).Component;
    await act(async () => {
      treeOpen = create(React.createElement(ScreenOpen, {
        theme,
        host: { id: "h1", label: "host" },
        layout: { compact: true, platform: "ios" },
        navigation: { openAgent: () => { if (navShouldThrow) throw new Error("Navigation crashed"); } },
        params: {},
      }));
    });
    // Case A: thread.open RPC rejects.
    openMode = "rpc-fail";
    const openBtn1 = treeOpen.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open thread for Card B");
    await act(async () => { openBtn1.props.onPress(); await Promise.resolve(); await Promise.resolve(); });
    assert.equal(openCheckCalls.length, 0);
    assert.match(textContent(treeOpen.toJSON()), /Import failed/);
    assert.match(textContent(treeOpen.toJSON()), /Check 2/);

    // Case B: thread.open RPC succeeds, but navigation.openAgent throws -> STILL must NOT acknowledge or clear error!
    openMode = "rpc-ok";
    navShouldThrow = true;
    const openBtn2 = treeOpen.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open thread for Card B");
    await act(async () => { openBtn2.props.onPress(); await Promise.resolve(); await Promise.resolve(); });
    assert.equal(openCheckCalls.length, 0);
    assert.match(textContent(treeOpen.toJSON()), /Navigation crashed/);
    assert.match(textContent(treeOpen.toJSON()), /Check 2/);
  } finally {
    if (treeOpen) await act(async () => { treeOpen.unmount(); });
    stopOpen();
  }

  // 2. Empty loading/stale feeds NEVER claim "All caught up", and real readOrderUpSummary probe
  //    renders malformed `{}` as unavailable vs genuine `0` as `0 engineering items` (Findings #7 & #8).
  const stateDir = await mkdtemp(join(tmpdir(), "buzz-catchup-probe-"));
  const stateFile = join(stateDir, "state.json");
  let probePayload = {};
  let currentAct = null;
  let currentInbox = null;
  const feedListeners = new Set();
  const useAct = () => React.useSyncExternalStore((cb) => { feedListeners.add(cb); return () => feedListeners.delete(cb); }, () => currentAct, () => currentAct);
  const useInb = () => React.useSyncExternalStore((cb) => { feedListeners.add(cb); return () => feedListeners.delete(cb); }, () => currentInbox, () => currentInbox);
  const setFeeds = (actNext, inboxNext = currentInbox) => {
    currentAct = actNext;
    currentInbox = inboxNext;
    for (const fn of feedListeners) fn();
  };

  const store = createCatchupStore({
    owner: viewer,
    currentActivity: () => currentAct,
    stateFile,
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    fetchImpl: async () =>
      probePayload === null
        ? { ok: false, body: { cancel: async () => {} } }
        : { ok: true, text: async () => JSON.stringify(probePayload) },
    now: () => nowMs,
  });

  const screens2 = new Map();
  let lastStatePromise = Promise.resolve();
  const client2 = {
    addScreen(entry) { screens2.set(entry.id, entry); return () => screens2.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        lastStatePromise = store.state();
        return lastStatePromise;
      }
      throw new Error(`Unexpected ${contract.name}`);
    },
  };
  const stop2 = contributeCatchupBoard(client2, useAct, useInb);
  let tree2 = null;
  try {
    const Screen2 = screens2.get(BOARD_SCREEN).Component;
    // Startup (activity: null, inbox: null) + malformed `{}` summary probe:
    await act(async () => {
      tree2 = create(React.createElement(Screen2, { theme, host: { id: "h1", label: "host" }, layout: { compact: false, platform: "web" }, params: {} }));
    });
    await act(async () => { await lastStatePromise; });
    const loadingText = textContent(tree2.toJSON());
    assert.match(loadingText, /Loading channel activity/);
    assert.doesNotMatch(loadingText, /All caught up/);

    // Expand Engineering with real `{}` probe -> unavailable (never false zero).
    const engBtn = tree2.root.findAllByType("Pressable").find((p) => /Engineering/.test(textContent(p)));
    assert.ok(engBtn);
    await act(async () => { engBtn.props.onPress(); });
    assert.match(textContent(tree2.toJSON()), /Engineering summary unavailable/);
    assert.doesNotMatch(textContent(tree2.toJSON()), /0 engineering items/);

    // Live empty activity arrives FIRST while inbox is still null -> MUST NOT claim "All caught up"!
    const emptyLiveAct = {
      status: "live",
      marker: { epoch: "ep-1", sequence: 2 },
      refreshedAt: nowMs,
      error: null,
      viewer,
      channels: [{ channel: opsChannel, name: "ops", canPost: true, threads: [] }],
    };
    await act(async () => { setFeeds(emptyLiveAct, null); });
    assert.match(textContent(tree2.toJSON()), /Loading channel activity/);
    assert.doesNotMatch(textContent(tree2.toJSON()), /All caught up/);

    // Pending inbox-only owner mention arrives -> immediately surfaces in Needs you!
    await act(async () => {
      setFeeds(emptyLiveAct, {
        status: "live",
        error: null,
        supported: true,
        items: [
          {
            channel: opsChannel,
            root_id: hex(99),
            preview: "Older budget approval",
            latest_event_time: nowSecs - 10,
            owner_mention: { unread: true, event_id: hex(991), event_time: nowSecs - 10, preview: "@you please approve" },
          },
        ],
      });
    });
    assert.match(textContent(tree2.toJSON()), /Older budget approval/);
    assert.match(textContent(tree2.toJSON()), /1 needs you/);

    // Stale activity feed with 0 cards -> "Channel activity is stale", never "All caught up".
    await act(async () => {
      setFeeds({ status: "stale", marker: { epoch: "ep-1", sequence: 1 }, refreshedAt: nowMs - 600_000, error: null, viewer, channels: [] }, inboxLive);
    });
    assert.match(textContent(tree2.toJSON()), /Channel activity is stale/);
    assert.doesNotMatch(textContent(tree2.toJSON()), /All caught up/);

    // Genuine zero from real probe + BOTH activity and inbox live & empty -> shows "All caught up" + "0 engineering items".
    probePayload = { needsYouCount: 0, hostAlias: "lab", fleetEnabled: false };
    await act(async () => { tree2.unmount(); tree2 = null; });
    await act(async () => {
      setFeeds({ status: "live", marker: { epoch: "ep-1", sequence: 3 }, refreshedAt: nowMs, error: null, viewer, channels: [] }, inboxLive);
      tree2 = create(React.createElement(Screen2, { theme, host: { id: "h1", label: "host" }, layout: { compact: false, platform: "web" }, params: {} }));
    });
    await act(async () => { await lastStatePromise; });
    assert.match(textContent(tree2.toJSON()), /All caught up/);
    const engBtn2 = tree2.root.findAllByType("Pressable").find((p) => /Engineering/.test(textContent(p)));
    await act(async () => { engBtn2.props.onPress(); });
    assert.match(textContent(tree2.toJSON()), /0 engineering items reported at the pass/);
  } finally {
    if (tree2) await act(async () => { tree2.unmount(); });
    stop2();
    await rm(stateDir, { recursive: true, force: true });
  }
});

test("overlapping check/uncheck serialization and openThread navigation races", { timeout: 10_000 }, async () => {
  const twoReadyActivity = makeActivity();
  twoReadyActivity.channels[0].threads[0] = {
    root: hex(1),
    messages: 2,
    people: ["You", "Forger"],
    starter: { pubkey: viewer, name: "You" },
    participants: [{ pubkey: viewer, name: "You" }],
    openable: true,
    lastAt: nowSecs - 90,
    lastAuthor: hex(101),
    lastPreview: "Card A finished.",
    rootPreview: "Card A",
    agents: [{ pubkey: hex(101), name: "Forger", owner: { pubkey: viewer, name: "You" }, state: "stopped", reason: "", source: "summary", at: nowSecs - 90, text: "Card A finished." }],
  };
  twoReadyActivity.channels[0].threads[1].rootPreview = "Card B";

  const keyA = scopedThreadCheckKey(viewer, opsChannel, hex(1));
  const keyB = scopedThreadCheckKey(viewer, opsChannel, hex(2));
  const inboxLive = { status: "live", error: null, supported: true, items: [] };

  // Part A: Overlapping check -> uncheck on Card A executes strictly in FIFO order on the server,
  // never letting a slow check overwrite the newer uncheck, and cleanly rolling back if uncheck fails.
  const rpcOrder = [];
  const check1 = deferred();
  const uncheck1 = deferred();
  const check2 = deferred();
  const uncheck2Fail = deferred();
  let checkIdx = 0;
  let uncheckIdx = 0;
  const screensA = new Map();
  const clientA = {
    addScreen(entry) { screensA.set(entry.id, entry); return () => screensA.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract, input) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      if (contract.name === "channels.catchup.check") {
        checkIdx += 1;
        rpcOrder.push(`check#${checkIdx}`);
        return checkIdx === 1 ? check1.promise : check2.promise;
      }
      if (contract.name === "channels.catchup.uncheck") {
        uncheckIdx += 1;
        rpcOrder.push(`uncheck#${uncheckIdx}`);
        return uncheckIdx === 1 ? uncheck1.promise : uncheck2Fail.promise;
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const stopA = contributeCatchupBoard(clientA, () => twoReadyActivity, () => inboxLive);
  let treeA = null;
  try {
    const ScreenA = screensA.get(BOARD_SCREEN).Component;
    await act(async () => {
      treeA = create(React.createElement(ScreenA, {
        theme,
        host: { id: "h1", label: "host" },
        layout: { compact: false, platform: "web" },
        navigation: { openAgent: () => {} },
        params: {},
      }));
    });
    await act(async () => { await Promise.resolve(); });

    // Click Check on Card A (in-flight check#1), then immediately click Reopen on Card A (queued uncheck#1).
    const checkBtnA = treeA.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Mark Card A checked");
    await act(async () => { checkBtnA.props.onPress(); });
    assert.deepEqual(rpcOrder, ["check#1"]);
    const reopenBtnA = treeA.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Move Card A back to Ready to check");
    assert.ok(reopenBtnA, "Card A optimistically moved to Done today with Reopen action");
    await act(async () => { reopenBtnA.props.onPress(); });
    // Serialized per key: uncheck#1 must NOT fire before check#1 settles!
    assert.deepEqual(rpcOrder, ["check#1"]);
    assert.match(textContent(treeA.toJSON()), /2 ready to check/);
    assert.match(textContent(treeA.toJSON()), /0 done today/);

    // check#1 resolves -> MUST NOT flip Card A back to Done, and now uncheck#1 fires!
    await act(async () => {
      check1.resolve({ key: keyA, checkedAtMs: (nowSecs - 90) * 1000, watermarkId: null });
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(rpcOrder, ["check#1", "uncheck#1"]);
    assert.match(textContent(treeA.toJSON()), /2 ready to check/);
    assert.match(textContent(treeA.toJSON()), /0 done today/);

    // uncheck#1 resolves -> Card A stays unchecked in Ready to check!
    await act(async () => {
      uncheck1.resolve({ key: keyA, removed: true });
      await Promise.resolve();
    });
    assert.match(textContent(treeA.toJSON()), /2 ready to check/);
    assert.match(textContent(treeA.toJSON()), /0 done today/);

    // Now test rollback: check#2 commits on server, then queued uncheck#2 rejects -> UI rolls back to Done 1 with error!
    const checkBtnA2 = treeA.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Mark Card A checked");
    await act(async () => { checkBtnA2.props.onPress(); });
    const reopenBtnA2 = treeA.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Move Card A back to Ready to check");
    await act(async () => { reopenBtnA2.props.onPress(); });
    await act(async () => {
      check2.resolve({ key: keyA, checkedAtMs: (nowSecs - 90) * 1000, watermarkId: null });
      await Promise.resolve();
      await Promise.resolve();
    });
    await act(async () => {
      uncheck2Fail.reject(new Error("Reopen failed on server"));
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.match(textContent(treeA.toJSON()), /Reopen failed on server/);
    assert.match(textContent(treeA.toJSON()), /1 done today/);
  } finally {
    if (treeA) await act(async () => { treeA.unmount(); });
    stopA();
  }

  // Part B: Overlapping openThread navigation races (A slow, B fast -> only B navigates & checks;
  // async navigation.openAgent rejection -> never checks).
  const openA = deferred();
  const openB = deferred();
  const openedAgents = [];
  const autoCheckedRoots = [];
  let rejectNavAsync = false;
  const screensB = new Map();
  const clientB = {
    addScreen(entry) { screensB.set(entry.id, entry); return () => screensB.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract, input) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      if (contract.name === "thread.open") {
        return input.root === hex(1) ? openA.promise : openB.promise;
      }
      if (contract.name === "channels.catchup.check") {
        autoCheckedRoots.push(input.root);
        return Promise.resolve({
          key: scopedThreadCheckKey(viewer, input.channel, input.root),
          checkedAtMs: input.checkedAtMs ?? nowMs,
          watermarkId: input.watermarkId ?? null,
        });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const stopB = contributeCatchupBoard(clientB, () => twoReadyActivity, () => inboxLive);
  let treeB = null;
  try {
    const ScreenB = screensB.get(BOARD_SCREEN).Component;
    await act(async () => {
      treeB = create(React.createElement(ScreenB, {
        theme,
        host: { id: "h1", label: "host" },
        layout: { compact: false, platform: "web" },
        navigation: {
          openAgent: ({ agentId }) => {
            if (rejectNavAsync) return Promise.reject(new Error("Async nav rejected"));
            openedAgents.push(agentId);
          },
        },
        params: {},
      }));
    });
    await act(async () => { await Promise.resolve(); });

    const openBtnA = treeB.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open thread for Card A");
    const openBtnB = treeB.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open thread for Card B");
    // Tap Open A (slow), then immediately tap Open B (fast).
    await act(async () => { openBtnA.props.onPress(); openBtnB.props.onPress(); });
    await act(async () => {
      openB.resolve({ agentId: "ag-B" });
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(openedAgents, ["ag-B"]);
    assert.deepEqual(autoCheckedRoots, [hex(2)]);

    // Stale openA resolves later -> MUST NOT navigate back to ag-A and MUST NOT auto-check Card A!
    await act(async () => {
      openA.resolve({ agentId: "ag-A" });
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(openedAgents, ["ag-B"]);
    assert.deepEqual(autoCheckedRoots, [hex(2)]);
    assert.match(textContent(treeB.toJSON()), /1 ready to check/);
    assert.match(textContent(treeB.toJSON()), /1 done today/);

    // Async rejection from navigation.openAgent on Card A -> shows error, never checks Card A!
    rejectNavAsync = true;
    const openBtnA2 = treeB.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open thread for Card A");
    await act(async () => {
      openBtnA2.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(autoCheckedRoots, [hex(2)]);
    assert.match(textContent(treeB.toJSON()), /Async nav rejected/);
    assert.match(textContent(treeB.toJSON()), /1 ready to check/);
    assert.equal(keyB !== keyA, true);
  } finally {
    if (treeB) await act(async () => { treeB.unmount(); });
    stopB();
  }
});
