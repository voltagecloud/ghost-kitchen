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
import { createActivity } from "./channels/server/activity.mjs";
import { createLinkedRuns } from "./channels/server/linked-runs.mjs";
import { createCatchupStore } from "./channels/server/catchup.mjs";
import { buildGhostKitchenCatchupBoard, scopedThreadCheckKey } from "./channels/shared/catchup-board.mjs";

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
    "export const openExternalUrl = async (url) => { if (globalThis.__failOpenUrl) throw new Error('openExternalUrl blocked'); globalThis.__openedUrls.push(url); };" +
    "export const useAgents = (opts) => (globalThis.__hostAgentGroups ? globalThis.__hostAgentGroups(opts) : []);",
  "@getpaseo/plugin/client/ui":
    'export const SidebarRow = "SidebarRow", Icon = "Icon";',
  "./clock": `export const useNowSecs = () => ${PINNED_NOW_SECS};`,
};

await build({
  stdin: {
    contents: [
      'export { contributeCatchupBoard, BOARD_SCREEN } from "./catchup-board.tsx";',
      'export { createBoardClientStore } from "./catchup-board-store.ts";',
      'export { buildEngineeringDestinations, createBoardLinkedRunsHook, projectVerifiedBoardLinks, sanitizeLinkForDisplay, selectUniqueThreadParents, threadParentGroupKey, useNoLinkedRuns } from "./catchup-board-linked.ts";',
      'export { goalHistory, goalReads } from "./linked-goals.tsx";',
      'export * as contracts from "../shared/contracts";',
    ].join("\n"),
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

const {
  contributeCatchupBoard,
  BOARD_SCREEN,
  buildEngineeringDestinations,
  createBoardLinkedRunsHook,
  projectVerifiedBoardLinks,
  sanitizeLinkForDisplay,
  selectUniqueThreadParents,
  threadParentGroupKey,
  goalHistory,
  goalReads,
  contracts,
  createBoardClientStore,
} = load(output);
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

function reviewFixture(activity, head = "a") {
  return {
    linkedBindings: activity.channels[0].threads.map(({ root }, index) => ({
      viewer, root, channel: opsChannel, epoch: activity.marker.epoch, state: "succeeded",
      runId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa" + index,
      prUrl: "https://github.com/example/app/pull/" + (index + 1),
      review: { state: "open", merged: false, assignee: viewer, action: "review", head, requestId: "1" },
    })),
    runOpeners: new Map(), runOpenError: null,
  };
}

function reviewTokens(activity) {
  const model = buildGhostKitchenCatchupBoard({ activity, nowMs, ...reviewFixture(activity) });
  return Object.fromEntries(model.cards.map(card => [card.key, card.watermarkId]));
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
  const stop = contributeCatchupBoard(client, () => actSnap, () => inboxSnap, () => reviewFixture(actSnap));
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
    assert.equal(sidebarItems.get("buzz-board").title, "Channels");
    assert.equal(screens.get("buzz-board").title, "Board");
    const opened = [];
    const openScreen = (target) => opened.push(target);
    const Sidebar = sidebarItems.get(BOARD_SCREEN).Component;
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      sideTree = create(React.createElement(Sidebar, { openScreen, currentScreen: null, theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" } }));
      tree = create(React.createElement(Screen, { theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" }, navigation: { openAgent: () => {} }, params: {} }));
    });
    const row = sideTree.root.findByType("SidebarRow");
    assert.equal(row.props.label, "Channels · 1 needs you · 1 ready");
    row.props.onPress();
    assert.deepEqual(opened, [{ screenId: "buzz-board" }]);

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
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Channels · 1 needs you");

    // Switch to Done pill and click Reopen -> sidebar immediately reflects `1 ready` again!
    const doneTab = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel?.startsWith("Done,"));
    await act(async () => { doneTab.props.onPress(); });
    const reopenBtn = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Move Board deck memo back to Ready to check");
    assert.ok(reopenBtn);
    await act(async () => { await reopenBtn.props.onPress(); });
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Channels · 1 needs you · 1 ready");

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
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Channels · 1 needs you · 1 ready");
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
  let head = "a";
  const stop = contributeCatchupBoard(client, useLiveActivity, () => inboxSnap, () => reviewFixture(clientActivity, head));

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

    head = "b"; // The second snapshot includes a new PR head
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

    // A clamped thread timestamp alone cannot acknowledge the new head.
    assert.match(textContent(tree.toJSON()), /Check 1/);
    await act(async () => {
      tree.root.findAllByType("Pressable").find(p => p.props.accessibilityLabel === "Mark Board deck memo checked").props.onPress();
      await pendingCheck;
    });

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

    // 4b. Same-second chatter leaves the acknowledged head alone.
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
    assert.match(sameSecText, /Check 0/);
    assert.match(sameSecText, /Done 1/);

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
    await assert.rejects(store.state(), /activity unavailable/);
    await assert.rejects(
      () => store.check({ channel: opsChannel, root: hex(2), checkedAtMs: newerEventSecs * 1000 }),
      /stale, mismatched, or unavailable/,
    );

    serverActivity = {
      ...clientActivity,
      status: "stale",
    };
    await assert.rejects(store.state(), /activity unavailable/);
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
  const stop = contributeCatchupBoard(client, () => twoReadyActivity, () => inboxLive, () => reviewFixture(twoReadyActivity));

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
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Channels");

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
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Channels");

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
        watermarks: reviewTokens(twoReadyActivity),
        updatedAt: nowMs,
        orderUp: null,
      });
      await Promise.resolve();
    });
    assert.match(textContent(tree.toJSON()), /Check 0/);
    assert.match(textContent(tree.toJSON()), /Done 2/);
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Channels");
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
  const stopOpen = contributeCatchupBoard(clientOpen, () => twoReadyActivity, () => inboxLive, () => reviewFixture(twoReadyActivity));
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
    currentActivity: () => currentAct ?? { status: "live", viewer, refreshedAt: nowMs, channels: [] },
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
    // Client subscription still loading while the daemon has a live empty snapshot:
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
    assert.match(textContent(tree2.toJSON()), /0 engineering items need attention/);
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
  const stopA = contributeCatchupBoard(clientA, () => twoReadyActivity, () => inboxLive, () => reviewFixture(twoReadyActivity));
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
      check1.resolve({ key: keyA, checkedAtMs: (nowSecs - 90) * 1000, watermarkId: reviewTokens(twoReadyActivity)[keyA] });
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
      check2.resolve({ key: keyA, checkedAtMs: (nowSecs - 90) * 1000, watermarkId: reviewTokens(twoReadyActivity)[keyA] });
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
  const stopB = contributeCatchupBoard(clientB, () => twoReadyActivity, () => inboxLive, () => reviewFixture(twoReadyActivity));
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

test("authenticated linkedRuns consumer enforces viewer isolation, revocation, ambiguity drop, and re-auth-before-open", { timeout: 10_000 }, async () => {
  const otherViewer = hex(0xfe);
  const runA = "aaaa1111-1111-4111-8111-111111111111";
  const runB = "bbbb2222-2222-4222-8222-222222222222";
  const handoffA = hex(0xa1);
  const handoffB = hex(0xb2);
  const parentA = "parent-agent-a";
  const parentB = "parent-agent-b";
  const updatedIso = new Date((nowSecs - 20) * 1000).toISOString();

  // 1. threadParentGroupKey excludes closed, archived, and background sessions; closed + live on the
  //    same route keeps the live parent (never suppressed as ambiguous); two live sessions drop fail-closed.
  const routeMeta1 = {
    "buzz-channels.channel": opsChannel,
    "buzz-channels.thread": `buzz://message?channel=${opsChannel}&id=${hex(1)}`,
  };
  const routeMeta2 = {
    "buzz-channels.channel": opsChannel,
    "buzz-channels.thread": `buzz://message?channel=${opsChannel}&id=${hex(2)}`,
  };
  assert.equal(
    threadParentGroupKey({ provider: "buzz-threads", status: "closed", metadata: routeMeta1 }),
    null,
    "closed session must be excluded before grouping",
  );
  const hostAgents = [
    { id: "closed-old", provider: "buzz-threads", status: "closed", metadata: routeMeta1 },
    { id: parentA, provider: "buzz-threads", status: "idle", metadata: routeMeta1 },
    { id: "closed-only", provider: "buzz-threads", status: "closed", metadata: routeMeta2 },
  ];
  const groupedFromPredicate = [];
  for (const ag of hostAgents) {
    const key = threadParentGroupKey(ag);
    if (!key) continue;
    const existing = groupedFromPredicate.find((g) => g.key === key);
    if (existing) existing.items.push({ id: ag.id });
    else groupedFromPredicate.push({ key, items: [{ id: ag.id }] });
  }
  const parentsFromPredicate = selectUniqueThreadParents(groupedFromPredicate);
  assert.equal(parentsFromPredicate.get(`${opsChannel}:${hex(1)}`), parentA, "closed+live keeps live parent");
  assert.equal(parentsFromPredicate.has(`${opsChannel}:${hex(2)}`), false, "closed-only produces zero parent");

  const uniqueParents = selectUniqueThreadParents([
    { key: JSON.stringify([opsChannel, hex(1)]), items: [{ id: parentA }] },
    { key: JSON.stringify([opsChannel, hex(2)]), items: [{ id: parentB }, { id: "parent-dup" }] },
  ]);
  assert.equal(uniqueParents.get(`${opsChannel}:${hex(1)}`), parentA);
  assert.equal(uniqueParents.has(`${opsChannel}:${hex(2)}`), false);

  const liveActivity = makeActivity();
  liveActivity.channels[0].threads[0] = {
    root: hex(1),
    messages: 2,
    people: ["You"],
    starter: { pubkey: viewer, name: "You" },
    participants: [{ pubkey: viewer, name: "You" }],
    openable: true,
    lastAt: nowSecs - 90,
    lastAuthor: viewer,
    lastPreview: "Kick off staging migration",
    rootPreview: "Staging migration thread",
    agents: [],
  };
  liveActivity.channels[0].threads[1] = {
    root: hex(2),
    messages: 2,
    people: ["Sam"],
    starter: { pubkey: otherViewer, name: "Sam" },
    participants: [{ pubkey: otherViewer, name: "Sam" }],
    openable: true,
    lastAt: nowSecs - 80,
    lastAuthor: otherViewer,
    lastPreview: "Partner onboarding sync",
    rootPreview: "Partner onboarding thread",
    agents: [],
  };
  const makeGoalRead = ({
    parentId,
    channel = opsChannel,
    root,
    generation = 0,
    readViewer = viewer,
    epoch = "ep-1",
    runId,
    handoffId,
    childId,
    state = "waiting",
    assignee = viewer,
    decisionId = "dec-1",
    question = "Approve staging DB migration?",
    openOrigin = "https://order-up.example",
  }) => ({
    parentId,
    channel,
    root,
    generation,
    viewer: readViewer,
    epoch,
    bindings: [
      {
        childId,
        handoffId,
        runId,
        revision: 1,
        attempt: 1,
        decisionId,
        openOrigin,
      },
    ],
    snapshots: [
      {
        version: 1,
        handoffId,
        channel,
        root,
        runId,
        revision: 1,
        state,
        goal: "Ship migration safely",
        step: "Waiting on confirmation",
        updatedAt: updatedIso,
        blocker: null,
        outcome: null,
        allowedActions: ["status", "open"],
        runLink: `${openOrigin}/runs/${runId}`,
        decision: state === "waiting" ? { id: decisionId, assignee, question } : null,
      },
    ],
  });

  // 2. Pure projection security checks: cross-viewer, guest channel, conflicted channel, duplicate runId across threads.
  const crossViewerRead = makeGoalRead({
    parentId: parentA,
    root: hex(1),
    readViewer: otherViewer,
    runId: runA,
    handoffId: handoffA,
    childId: "child-a",
  });
  const crossResult = projectVerifiedBoardLinks({
    activity: liveActivity,
    reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: crossViewerRead }],
    nowSecs,
    getActivity: () => liveActivity,
    isStillMounted: () => true,
    currentGeneration: () => 0,
  });
  assert.equal(crossResult.linkedBindings.length, 0, "cross-viewer GoalRead must be dropped");

  const finished = makeGoalRead({
    parentId: parentA, root: hex(1), runId: runA, handoffId: handoffA, childId: "child-a", state: "succeeded",
  });
  const grant = { state: "open", merged: false, assignee: viewer, action: "review", head: "a", requestId: "1" };
  finished.bindings[0].prUrl = "https://github.com/example/app/pull/123";
  finished.bindings[0].review = grant;
  const projectFinished = () => projectVerifiedBoardLinks({
    activity: liveActivity,
    reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: finished }],
    nowSecs, getActivity: () => liveActivity, isStillMounted: () => true, currentGeneration: () => 0,
  }).linkedBindings[0];
  assert.deepEqual(projectFinished()?.review, grant);
  assert.equal(projectFinished()?.prUrl, finished.bindings[0].prUrl);
  assert.equal(projectFinished()?.prOpenUnmerged, true);
  finished.bindings[0].review = { ...grant, assignee: otherViewer };
  const otherReviewerProjected = projectFinished();
  assert.equal(otherReviewerProjected?.review, null);
  assert.equal(otherReviewerProjected?.prOpenUnmerged, true);
  const otherReviewerBoard = buildGhostKitchenCatchupBoard({
    activity: liveActivity,
    nowMs,
    localDayStartMs: nowMs - 3600_000,
    linkedBindings: otherReviewerProjected ? [otherReviewerProjected] : [],
  });
  const otherReviewerCard = otherReviewerBoard.cards.find((c) => c.root === hex(1));
  assert.equal(otherReviewerCard?.bucket, "done_today");
  assert.equal(otherReviewerCard?.canCheck, false);
  assert.equal(otherReviewerCard?.driveState, "waiting_external");
  assert.equal(otherReviewerBoard.attentionCount, 0);
  assert.equal(otherReviewerBoard.driveCounts.waiting_external, 1);

  finished.bindings[0].review = { ...grant, assignee: otherViewer, state: "closed" };
  const closedOtherProjected = projectFinished();
  assert.equal(closedOtherProjected?.review, null);
  assert.equal(closedOtherProjected?.prOpenUnmerged, false);
  const closedOtherBoard = buildGhostKitchenCatchupBoard({
    activity: liveActivity,
    nowMs,
    localDayStartMs: nowMs - 3600_000,
    linkedBindings: closedOtherProjected ? [closedOtherProjected] : [],
  });
  assert.equal(closedOtherBoard.cards.find((c) => c.root === hex(1))?.driveState, "done");
  assert.equal(closedOtherBoard.driveCounts.waiting_external, 0);

  finished.bindings[0].review = null;
  const missingReviewProjected = projectFinished();
  assert.equal(missingReviewProjected?.review, null);
  assert.equal(missingReviewProjected?.prOpenUnmerged, false);
  const missingReviewBoard = buildGhostKitchenCatchupBoard({
    activity: liveActivity,
    nowMs,
    localDayStartMs: nowMs - 3600_000,
    linkedBindings: missingReviewProjected ? [missingReviewProjected] : [],
  });
  assert.equal(missingReviewBoard.cards.find((c) => c.root === hex(1))?.driveState, "done");
  assert.equal(missingReviewBoard.driveCounts.waiting_external, 0);

  // Revoked channel and mismatched viewer drop prOpenUnmerged completely (no review/attention/waiting leak).
  finished.bindings[0].review = { ...grant, assignee: otherViewer };
  const revokedAct = structuredClone(liveActivity);
  revokedAct.channels[0].canPost = false;
  assert.equal(
    projectVerifiedBoardLinks({
      activity: revokedAct,
      reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: finished }],
      nowSecs, getActivity: () => revokedAct, isStillMounted: () => true, currentGeneration: () => 0,
    }).linkedBindings.length,
    0,
  );
  const mismatchedViewerFinished = { ...finished, viewer: otherViewer };
  assert.equal(
    projectVerifiedBoardLinks({
      activity: liveActivity,
      reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: mismatchedViewerFinished }],
      nowSecs, getActivity: () => liveActivity, isStillMounted: () => true, currentGeneration: () => 0,
    }).linkedBindings.length,
    0,
  );
  if (otherReviewerProjected) {
    const revokedDirectBoard = buildGhostKitchenCatchupBoard({
      activity: revokedAct,
      nowMs,
      localDayStartMs: nowMs - 3600_000,
      linkedBindings: [otherReviewerProjected],
    });
    assert.equal(revokedDirectBoard.cards.find((c) => c.root === hex(1))?.driveState, "done");
    assert.equal(revokedDirectBoard.driveCounts.waiting_external, 0);
    assert.equal(revokedDirectBoard.attentionCount, 0);

    const wrongViewerDirectBoard = buildGhostKitchenCatchupBoard({
      activity: liveActivity,
      nowMs,
      localDayStartMs: nowMs - 3600_000,
      linkedBindings: [{ ...otherReviewerProjected, viewer: otherViewer }],
    });
    assert.equal(wrongViewerDirectBoard.cards.find((c) => c.root === hex(1))?.driveState, "done");
    assert.equal(wrongViewerDirectBoard.driveCounts.waiting_external, 0);
    assert.equal(wrongViewerDirectBoard.attentionCount, 0);
  }

  const guestActivity = structuredClone(liveActivity);
  guestActivity.channels[0].canPost = false;
  const guestRead = makeGoalRead({ parentId: parentA, root: hex(1), runId: runA, handoffId: handoffA, childId: "child-a" });
  assert.equal(
    projectVerifiedBoardLinks({
      activity: guestActivity,
      reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: guestRead }],
      nowSecs,
      getActivity: () => guestActivity,
      isStillMounted: () => true,
      currentGeneration: () => 0,
    }).linkedBindings.length,
    0,
    "read-only/guest channel must receive zero linked bindings",
  );

  const dupRunResult = projectVerifiedBoardLinks({
    activity: liveActivity,
    reads: [
      { parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: guestRead },
      {
        parentId: parentB,
        channel: opsChannel,
        root: hex(2),
        generation: 0,
        read: makeGoalRead({ parentId: parentB, root: hex(2), runId: runA, handoffId: handoffB, childId: "child-b" }),
      },
    ],
    nowSecs,
    getActivity: () => liveActivity,
    isStillMounted: () => true,
    currentGeneration: () => 0,
  });
  assert.equal(dupRunResult.linkedBindings.length, 0, "duplicate runId across two routes drops both");
  assert.equal(dupRunResult.runOpeners.size, 0, "duplicate runId drops all openers too");

  // 2b. Nullable schema & strict no-grant-inference checks (matching PR #39 reference constraints):
  // - waiting with decision: null -> running (never needs_you)
  // - waiting with assignee === viewer but MISSING binding.decisionId -> running (never infers grant!)
  // - allowedActions: ["status"] (no "open") & runLink: null -> status folds, zero runOpener
  const noGrantRead = makeGoalRead({
    parentId: parentA,
    root: hex(1),
    runId: runA,
    handoffId: handoffA,
    childId: "child-a",
    state: "waiting",
    assignee: viewer,
    question: "Should never surface without decisionId grant",
  });
  delete noGrantRead.bindings[0].decisionId;
  noGrantRead.snapshots[0].allowedActions = ["status"];
  noGrantRead.snapshots[0].runLink = null;
  const noGrantResult = projectVerifiedBoardLinks({
    activity: liveActivity,
    reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: noGrantRead }],
    nowSecs,
    getActivity: () => liveActivity,
    isStillMounted: () => true,
    currentGeneration: () => 0,
  });
  assert.equal(noGrantResult.linkedBindings.length, 1);
  assert.equal(noGrantResult.linkedBindings[0].state, "running", "missing decisionId grant must not infer needs_you");
  assert.equal(noGrantResult.linkedBindings[0].blocker, null);
  assert.equal(noGrantResult.runOpeners.size, 0, "status-only allowedActions & null runLink emit no opener");

  const nullDecisionRead = makeGoalRead({
    parentId: parentA,
    root: hex(1),
    runId: runA,
    handoffId: handoffA,
    childId: "child-a",
    state: "waiting",
    assignee: viewer,
  });
  nullDecisionRead.snapshots[0].decision = null;
  const nullDecisionResult = projectVerifiedBoardLinks({
    activity: liveActivity,
    reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: nullDecisionRead }],
    nowSecs,
    getActivity: () => liveActivity,
    isStillMounted: () => true,
    currentGeneration: () => 0,
  });
  assert.equal(nullDecisionResult.linkedBindings[0]?.state, "running", "nullable decision=null must not page viewer");
  assert.equal(nullDecisionResult.linkedBindings[0]?.blocker, null);

  // Null read (revocation response) clears all bindings and openers.
  const nullReadResult = projectVerifiedBoardLinks({
    activity: liveActivity,
    reads: [{ parentId: parentA, channel: opsChannel, root: hex(1), generation: 0, read: null }],
    nowSecs,
    getActivity: () => liveActivity,
    isStillMounted: () => true,
    currentGeneration: () => 0,
  });
  assert.equal(nullReadResult.linkedBindings.length, 0);
  assert.equal(nullReadResult.runOpeners.size, 0);

  // 3. End-to-end live CatchupBoardScreen + BoardSidebar with shared goalReads stream,
  //    non-viewer decision isolation, re-authorized Open run, and mid-flight revocation!
  let currentAct = liveActivity;
  const actListeners = new Set();
  const useLiveAct = () => React.useSyncExternalStore(
    (cb) => { actListeners.add(cb); return () => actListeners.delete(cb); },
    () => currentAct,
    () => currentAct,
  );
  const inboxLive = { status: "live", error: null, supported: true, items: [] };

  let fetchCalls = [];
  let pendingReauth = null;
  const fetchRead = async (input) => {
    fetchCalls.push(input);
    if (pendingReauth && input.root === hex(1)) return pendingReauth.promise;
    if (input.root === hex(1)) {
      return makeGoalRead({
        parentId: parentA,
        root: hex(1),
        generation: input.generation,
        runId: runA,
        handoffId: handoffA,
        childId: "child-a",
        state: "waiting",
        assignee: viewer,
        question: "Approve staging DB migration?",
      });
    }
    if (input.root === hex(2)) {
      return makeGoalRead({
        parentId: parentB,
        root: hex(2),
        generation: input.generation,
        runId: runB,
        handoffId: handoffB,
        childId: "child-b",
        state: "waiting",
        assignee: otherViewer,
        question: "SECRET_OTHER_VIEWER_QUESTION",
      });
    }
    return null;
  };

  // Minimal SharedReadStream built on the real `goalReads` + `goalHistory` trust boundary (with peekLatest).
  const history = goalHistory();
  const streams = new Map();
  const denied = new WeakMap();
  const readStream = {
    watch(input, notify) {
      const key = JSON.stringify([input.parentId, input.channel, input.root, input.generation]);
      let entry = streams.get(key);
      if (!entry) {
        let authAttempt = 0;
        let latestAuthRead = undefined;
        const trackedAuthFetch = async (args) => {
          const attempt = ++authAttempt;
          latestAuthRead = undefined;
          try {
            const result = await fetchRead(args);
            if (attempt === authAttempt) latestAuthRead = result ?? null;
            return result;
          } catch (err) {
            if (attempt === authAttempt) latestAuthRead = null;
            throw err;
          }
        };
        const reads = goalReads(trackedAuthFetch, (url) => { globalThis.__openedUrls.push(url); }, history);
        const refresh = async () => {
          const finish = reads.begin();
          if (currentAct?.status !== "live" || denied.get(currentAct)?.has(input.channel.toLowerCase())) {
            authAttempt += 1;
            latestAuthRead = undefined;
            return finish(null);
          }
          try {
            finish(await fetchRead(input));
          } catch {
            finish(null);
          }
        };
        actListeners.add(refresh);
        void refresh();
        entry = {
          reads,
          input,
          count: 0,
          stop: () => actListeners.delete(refresh),
          getLatestFetched: () => latestAuthRead,
          clearLatestFetched: () => {
            if (!reads.get()?.checking) {
              authAttempt += 1;
              latestAuthRead = undefined;
            }
          },
          resetLatestFetched: () => {
            authAttempt += 1;
            latestAuthRead = undefined;
          },
        };
        streams.set(key, entry);
      }
      entry.count += 1;
      const unsub = entry.reads.subscribe(notify);
      return () => {
        unsub();
        if (--entry.count === 0) {
          entry.stop();
          entry.resetLatestFetched();
          entry.reads.begin()(null);
          streams.delete(key);
        }
      };
    },
    peek(input) {
      const key = JSON.stringify([input.parentId, input.channel, input.root, input.generation]);
      return streams.get(key)?.reads.get() ?? null;
    },
    peekLatest(input) {
      const key = JSON.stringify([input.parentId, input.channel, input.root, input.generation]);
      return streams.get(key)?.getLatestFetched();
    },
    clearLatest(input) {
      const key = JSON.stringify([input.parentId, input.channel, input.root, input.generation]);
      streams.get(key)?.clearLatestFetched();
    },
    revoke(channel) {
      if (currentAct) denied.set(currentAct, new Set([...(denied.get(currentAct) ?? []), channel.toLowerCase()]));
      for (const entry of streams.values()) {
        if (entry.input.channel.toLowerCase() === channel.toLowerCase()) {
          entry.resetLatestFetched();
          entry.reads.begin()(null);
        }
      }
    },
  };

  const useBoardLinked = createBoardLinkedRunsHook({
    useActivity: useLiveAct,
    getActivity: () => currentAct,
    readStream,
    useHostAgents: () => [
      { key: JSON.stringify([opsChannel, hex(1)]), items: [{ id: parentA }] },
      { key: JSON.stringify([opsChannel, hex(2)]), items: [{ id: parentB }] },
    ],
    nowSecsFn: () => nowSecs,
  });

  const screens = new Map();
  const sidebarItems = new Map();
  const client = {
    addScreen(entry) { screens.set(entry.id, entry); return () => screens.delete(entry.id); },
    addSidebarHeaderItem(entry) { sidebarItems.set(entry.id, entry); return () => sidebarItems.delete(entry.id); },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  globalThis.__openedUrls = [];
  const stop = contributeCatchupBoard(client, useLiveAct, () => inboxLive, useBoardLinked);
  let sideTree = null;
  let tree = null;
  try {
    const Sidebar = sidebarItems.get(BOARD_SCREEN).Component;
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      sideTree = create(React.createElement(Sidebar, {
        openScreen: () => {},
        currentScreen: null,
        theme,
        host: { id: "h1", label: "host" },
        layout: { compact: false, platform: "web" },
      }));
      tree = create(React.createElement(Screen, {
        theme,
        host: { id: "h1", label: "host" },
        layout: { compact: false, platform: "web" },
        navigation: { openAgent: () => {} },
        params: {},
      }));
    });
    await act(async () => { await Promise.resolve(); await Promise.resolve(); });

    const rendered = textContent(tree.toJSON());
    // Card A (viewer's decision) folds into Needs you with its verified question; Card B (otherViewer's decision)
    // stays in In progress and NEVER leaks SECRET_OTHER_VIEWER_QUESTION!
    assert.match(rendered, /1 needs you · 1 working · 0 done today/);
    assert.match(rendered, /Approve staging DB migration\?/);
    assert.doesNotMatch(rendered, /SECRET_OTHER_VIEWER_QUESTION/);
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Channels · 1 needs you · 1 working");

    // Clicking "Open run ↗" on Card A re-authorizes via linkedRuns before calling openExternalUrl!
    const openRunBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open linked run for Staging migration thread");
    assert.ok(openRunBtn, "Open run button rendered for verified linked run");
    const callsBeforeOpen = fetchCalls.length;
    await act(async () => {
      openRunBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.ok(fetchCalls.length > callsBeforeOpen, "re-authorized via linkedRuns before opening");
    assert.deepEqual(globalThis.__openedUrls, [`https://order-up.example/runs/${runA}`]);

    // Blocker #2 regression: reauthorization returns Run A alongside a distinct valid Run B on the
    // same thread -> newly ambiguous route MUST be blocked before dispatch (openExternalUrl never called)!
    globalThis.__openedUrls = [];
    pendingReauth = deferred();
    const openRunBtnAmbig = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open linked run for Staging migration thread");
    await act(async () => { openRunBtnAmbig.props.onPress(); });
    const runC = "cccc3333-3333-4333-8333-333333333333";
    const handoffC = hex(0xc3);
    const ambigRead = makeGoalRead({
      parentId: parentA,
      root: hex(1),
      generation: 0,
      runId: runA,
      handoffId: handoffA,
      childId: "child-a",
      state: "waiting",
      assignee: viewer,
    });
    ambigRead.bindings.push({
      childId: "child-c",
      handoffId: handoffC,
      runId: runC,
      revision: 1,
      attempt: 1,
      decisionId: "dec-c",
      openOrigin: "https://order-up.example",
    });
    ambigRead.snapshots.push({
      version: 1,
      handoffId: handoffC,
      channel: opsChannel,
      root: hex(1),
      runId: runC,
      revision: 1,
      state: "running",
      goal: "Second run on same thread",
      step: "Running checks",
      updatedAt: updatedIso,
      blocker: null,
      outcome: null,
      allowedActions: ["status", "open"],
      runLink: `https://order-up.example/runs/${runC}`,
      decision: null,
    });
    await act(async () => {
      pendingReauth.resolve(ambigRead);
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(globalThis.__openedUrls, [], "newly ambiguous route during reauth must never open URL");

    // Blocker #2b (overlapping refresh ordering): Open run A starts authorization (deferred),
    // an overlapping activity refresh publishes A alone (advancing `serial`), and THEN the
    // authorization reread returns A + distinct valid B -> MUST STILL refuse to open!
    pendingReauth = null;
    await act(async () => {
      for (const cb of actListeners) cb();
      await Promise.resolve();
      await Promise.resolve();
    });
    const authDeferred = deferred();
    let interceptNextRoot1 = true;
    const origFetchRead = fetchRead;
    const savedPendingReauth = pendingReauth;
    pendingReauth = {
      get promise() {
        if (interceptNextRoot1) {
          interceptNextRoot1 = false;
          return authDeferred.promise;
        }
        return Promise.resolve(
          makeGoalRead({
            parentId: parentA,
            root: hex(1),
            generation: 0,
            runId: runA,
            handoffId: handoffA,
            childId: "child-a",
            state: "waiting",
            assignee: viewer,
            question: "Approve staging DB migration?",
          }),
        );
      },
    };
    const openRunBtnOverlap = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open linked run for Staging migration thread");
    assert.ok(openRunBtnOverlap);
    await act(async () => { openRunBtnOverlap.props.onPress(); });
    // Overlapping activity refresh publishes A alone while authDeferred is still pending (changes serial!).
    await act(async () => {
      for (const cb of actListeners) cb();
      await Promise.resolve();
      await Promise.resolve();
    });
    // Now authDeferred resolves with A + distinct valid B -> peekLatest catches it without overwriting refresh!
    await act(async () => {
      authDeferred.resolve(ambigRead);
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(
      globalThis.__openedUrls,
      [],
      "overlapping refresh publishing A alone must not bypass ambiguity in authorization response",
    );
    void origFetchRead;
    void savedPendingReauth;
    pendingReauth = null;
    // Restore clean single-run read and verify a subsequent clean open succeeds (no stale auth poisoning!).
    await act(async () => {
      for (const cb of actListeners) cb();
      await Promise.resolve();
      await Promise.resolve();
    });
    const openRunBtnAfterAmbig = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open linked run for Staging migration thread");
    assert.ok(openRunBtnAfterAmbig);
    await act(async () => {
      openRunBtnAfterAmbig.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(
      globalThis.__openedUrls,
      [`https://order-up.example/runs/${runA}`],
      "clean open after rejected ambiguous attempt must succeed once ambiguity clears",
    );

    // Mid-flight revocation: start Open run (deferred), revoke channel BEFORE re-auth settles ->
    // UI immediately strips linked decision & Open run button, and openExternalUrl is NEVER called!
    globalThis.__openedUrls = [];
    pendingReauth = deferred();
    const openRunBtn2 = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open linked run for Staging migration thread");
    await act(async () => { openRunBtn2.props.onPress(); });
    assert.match(textContent(tree.toJSON()), /Checking…/);
    await act(async () => {
      useBoardLinked.revoke(opsChannel);
      await Promise.resolve();
    });
    assert.doesNotMatch(textContent(tree.toJSON()), /Approve staging DB migration\?/);
    assert.equal(
      tree.root.findAllByType("Pressable").find((p) => /Open linked run/.test(p.props.accessibilityLabel ?? "")),
      undefined,
    );
    await act(async () => {
      pendingReauth.resolve(
        makeGoalRead({
          parentId: parentA,
          root: hex(1),
          generation: 0,
          runId: runA,
          handoffId: handoffA,
          childId: "child-a",
          state: "waiting",
          assignee: viewer,
        }),
      );
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(globalThis.__openedUrls, [], "revoked channel must never open cached/stale run URL");
  } finally {
    if (sideTree) await act(async () => { sideTree.unmount(); });
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }

  // 4. Blocker #1 & #3 regression: real createCatchupStore with 6 same-second stopped agents +
  //    32-char lastAtRevision + completed linked run NEWER than thread (10:05 vs 10:00):
  //    - Review watermark fits the persisted limit
  //    - Check persists cleanly across remount readback
  //    - Temporary linked-read outage (`linkedBindings: null`) keeps thread in Done today!
  //    - Restoring the SAME linked run keeps thread in Done today!
  //    - Only a new review revision resurfaces in Ready to check.
  const realDir = await mkdtemp(join(tmpdir(), "buzz-catchup-linked-check-"));
  const realStateFile = join(realDir, "state.json");
  const threadLastSecs = nowSecs - 600; // 10:00
  let linkedCompletedIso = new Date((nowSecs - 300) * 1000).toISOString(); // 10:05 (newer than thread!)
  let linkedOutcomeText = "PR #42 awaits review";
  let linkedOutage = false;
  const sixSameSecondAgents = Array.from({ length: 6 }, (_, idx) => ({
    pubkey: hex(0x500 + idx),
    name: `Agent${idx + 1}`,
    owner: { pubkey: viewer, name: "You" },
    state: "stopped",
    reason: "",
    source: "summary",
    at: threadLastSecs,
    text: `Summary from agent ${idx + 1}`,
  }));
  const threadAct = {
    status: "live",
    marker: { epoch: "ep-linked", sequence: 1 },
    refreshedAt: nowMs,
    error: null,
    viewer,
    channels: [
      {
        directory: "ops",
        path: "/w/ops",
        channel: opsChannel,
        name: "ops",
        people: ["You"],
        canPost: true,
        threads: [
          {
            root: hex(1),
            messages: 7,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: threadLastSecs,
            lastAtRevision: "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6",
            lastAuthor: viewer,
            lastPreview: "Please run migration check",
            rootPreview: "Migration completion check",
            agents: sixSameSecondAgents,
          },
        ],
      },
    ],
  };
  const realStore = createCatchupStore({
    owner: viewer,
    currentActivity: () => threadAct,
    stateFile: realStateFile,
    env: {},
    now: () => nowMs,
  });
  let linkedStatePromise = Promise.resolve();
  let linkedCheckPromise = Promise.resolve();
  const realScreens = new Map();
  const realClient = {
    addScreen(entry) { realScreens.set(entry.id, entry); return () => realScreens.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract, input) {
      const parsed = contract.input.parse(input);
      if (contract.name === "channels.catchup.state") {
        linkedStatePromise = realStore.state();
        return linkedStatePromise;
      }
      if (contract.name === "channels.catchup.check") {
        linkedCheckPromise = realStore.check(parsed);
        return linkedCheckPromise;
      }
      if (contract.name === "channels.catchup.uncheck") {
        linkedCheckPromise = realStore.uncheck(parsed);
        return linkedCheckPromise;
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  let reviewHead = "a";
  const makeLinkedHook = () => () => ({
    linkedBindings: linkedOutage
      ? null
      : [
          {
            viewer,
            epoch: "ep-linked",
            channel: opsChannel,
            root: hex(1),
            runId: runA,
            state: "succeeded",
            step: "Done",
            blocker: null,
            outcome: linkedOutcomeText,
            updatedAt: linkedCompletedIso,
            prUrl: "https://github.com/example/app/pull/42",
            review: { state: "open", merged: false, assignee: viewer, action: "review", head: reviewHead, requestId: "1" },
          },
        ],
    runOpeners: new Map(),
    runOpenError: null,
  });
  const stopReal = contributeCatchupBoard(realClient, () => threadAct, () => inboxLive, makeLinkedHook());
  let realTree = null;
  try {
    const RealScreen = realScreens.get(BOARD_SCREEN).Component;
    const remount = async () => {
      if (realTree) await act(async () => { realTree.unmount(); realTree = null; });
      await act(async () => {
        realTree = create(React.createElement(RealScreen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: false, platform: "web" },
          params: {},
        }));
      });
      await act(async () => { await linkedStatePromise; });
    };

    await remount();
    assert.match(textContent(realTree.toJSON()), /1 ready to check/);
    assert.match(textContent(realTree.toJSON()), /PR #42 awaits review/);

    // Check the completed linked run -> persists cleanly through real store WITHOUT bouncing back!
    const chkBtn = realTree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Mark Migration completion check checked");
    assert.ok(chkBtn);
    await act(async () => {
      chkBtn.props.onPress();
      await linkedCheckPromise;
    });
    const persistedAfterCheck = await realStore.state();
    const persistedWm = persistedAfterCheck.watermarks[scopedThreadCheckKey(viewer, opsChannel, hex(1))];
    assert.match(persistedWm, /^review:[0-9a-f]{32}$/);
    assert.match(textContent(realTree.toJSON()), /0 ready to check/);
    assert.match(textContent(realTree.toJSON()), /1 done today/);

    // Fresh remount readback -> stays in Done today!
    await remount();
    assert.match(textContent(realTree.toJSON()), /0 ready to check/);
    assert.match(textContent(realTree.toJSON()), /1 done today/);

    // Temporary linked-read outage (`linkedBindings: null`) -> MUST NOT resurrect checked card!
    linkedOutage = true;
    await remount();
    assert.doesNotMatch(textContent(realTree.toJSON()), /ready to check/i);
    assert.match(textContent(realTree.toJSON()), /1 done today/);

    // Linked read recovers with the EXACT SAME linked completion -> stays in Done today!
    linkedOutage = false;
    await remount();
    assert.match(textContent(realTree.toJSON()), /0 ready to check/);
    assert.match(textContent(realTree.toJSON()), /1 done today/);

    // Incidental updates cannot restore a checked review. A new head can.
    linkedCompletedIso = new Date((nowSecs - 60) * 1000).toISOString();
    linkedOutcomeText = "Follow-up verification succeeded";
    await remount();
    assert.match(textContent(realTree.toJSON()), /0 ready to check/);
    reviewHead = "b";
    await remount();
    assert.match(textContent(realTree.toJSON()), /1 ready to check/);
    assert.match(textContent(realTree.toJSON()), /Follow-up verification succeeded/);
    linkedOutage = true;
    await remount();
    assert.doesNotMatch(textContent(realTree.toJSON()), /Reopen|✓ Checked/);

    // 5. Phase A legacy watermark compatibility regression (GK-only & linked):
    //    Seed a ~114-char Phase A raw watermark (32-char lastAtRevision + 3 same-second stopped agents)
    //    directly in realStore. Upgrading to compact hashed thread tokens MUST keep unchanged thread in
    //    Done today, including after an unrelated same-second reply.
    const threeSameSecondAgents = sixSameSecondAgents.slice(0, 3);
    const legacyRev = "b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7";
    const legacyAgentsPart = threeSameSecondAgents
      .map((a) => `${a.pubkey.toLowerCase().slice(-12)}:${a.state}`)
      .sort()
      .join(",");
    const phaseALegacyWm = `t:${threadLastSecs}|rev:${legacyRev}|a:${legacyAgentsPart}`;
    assert.ok(phaseALegacyWm.length > 96 && phaseALegacyWm.length <= 160, `expected Phase A watermark in 97..160 range, got len=${phaseALegacyWm.length}`);
    threadAct.channels[0].threads[0].lastAtRevision = legacyRev;
    threadAct.channels[0].threads[0].agents = threeSameSecondAgents;
    linkedOutage = true;
    await realStore.check({
      channel: opsChannel,
      root: hex(1),
      activityMs: threadLastSecs * 1000,
      watermarkId: phaseALegacyWm,
    });
    await remount();
    assert.doesNotMatch(textContent(realTree.toJSON()), /ready to check/i, "unchanged Phase A checked thread must stay Done today");
    assert.match(textContent(realTree.toJSON()), /1 done today/, "unchanged Phase A checked thread must stay Done today");
    // A same-second event cannot establish a review.
    threadAct.channels[0].threads[0].lastAtRevision = "c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8";
    await remount();
    assert.doesNotMatch(textContent(realTree.toJSON()), /ready to check/i, "a same-second event alone cannot establish a review");
  } finally {
    if (realTree) await act(async () => { realTree.unmount(); });
    stopReal();
    await rm(realDir, { recursive: true, force: true });
  }
});

test("Engineering navigation renders verified deep links, copy-link error fallback, and loopback sidebar fallback", { timeout: 10_000 }, async () => {
  // 1. Pure URL destination builder rejects unsafe/credentialed/loopback/reserved-path URLs,
  //    preserves configured path prefix, strips query & fragment, and never generates /fleet or /api/ links.
  assert.deepEqual(buildEngineeringDestinations(null), []);
  assert.deepEqual(buildEngineeringDestinations("javascript:alert(1)"), []);
  assert.deepEqual(buildEngineeringDestinations("https://user:pass@order-up.example/"), []);
  assert.deepEqual(buildEngineeringDestinations("http://127.0.0.1:8741/"), []);
  assert.deepEqual(buildEngineeringDestinations("http://localhost:8741/"), []);
  assert.deepEqual(buildEngineeringDestinations("http://localhost.:8741/"), []);
  assert.deepEqual(buildEngineeringDestinations("http://[::1]:8741/"), []);
  assert.deepEqual(buildEngineeringDestinations("http://[::ffff:127.0.0.1]:8741/"), []);
  assert.deepEqual(buildEngineeringDestinations("https://order-up.example/api/v1/"), []);
  assert.deepEqual(buildEngineeringDestinations("https://order-up.example/fleet/"), []);
  assert.deepEqual(buildEngineeringDestinations("https://order-up.example/ops/api/v1"), []);
  const destinations = buildEngineeringDestinations("https://order-up.example/ops/?token=secret#frag");
  assert.deepEqual(
    destinations.map((d) => [d.id, d.url]),
    [
      ["pass", "https://order-up.example/ops/"],
      ["builder", "https://order-up.example/ops/builder/"],
      ["health", "https://order-up.example/ops/health"],
      ["evals", "https://order-up.example/ops/evals"],
      ["providers", "https://order-up.example/ops/providers"],
    ],
  );
  assert.ok(destinations.every((d) => !d.url.includes("?") && !d.url.includes("#") && !d.url.includes("/api/") && !d.url.includes("/fleet")));

  // 2. Pinned host WITH orderUpWebUrl (including query/fragment to prove stripping) + fleetEnabled:
  //    deep links preserve path prefix without query/fragment, Fleet points to standalone sidebar,
  //    and failed openExternalUrl copies only the clean link.
  globalThis.__openedUrls = [];
  globalThis.__failOpenUrl = false;
  let orderUpSnap = {
    reachable: true,
    webUrl: "https://order-up.example/ops/?token=secret#frag",
    summary: { needsYouCount: 2, hostAlias: "voltage", fleetEnabled: true },
  };
  const { screens, stop } = setupPlugin({
    rpcHandler: async (name) => {
      if (name === "channels.catchup.state") {
        return { checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: orderUpSnap };
      }
      throw new Error(`Unexpected ${name}`);
    },
  });
  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(React.createElement(Screen, {
        theme,
        host: { id: "h1", label: "host" },
        layout: { compact: false, platform: "web" },
        params: {},
      }));
    });
    await act(async () => { await Promise.resolve(); });

    const engBtn = tree.root.findAllByType("Pressable").find((p) => /Engineering/.test(textContent(p)));
    await act(async () => { engBtn.props.onPress(); });
    const drawerText = textContent(tree.toJSON());
    for (const label of ["Pass ↗", "Builder ↗", "Health ↗", "Evals ↗", "Providers ↗"]) {
      assert.ok(drawerText.includes(label), `expected Engineering destination ${label}`);
    }
    assert.match(drawerText, /Fleet is available in the standalone order up plugin in the Paseo sidebar/);
    assert.doesNotMatch(drawerText, /token=secret|#frag|\/api\/v1\/fleet/);

    const builderBtn = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open Order Up Builder");
    await act(async () => { builderBtn.props.onPress(); await Promise.resolve(); });
    assert.deepEqual(globalThis.__openedUrls, ["https://order-up.example/ops/builder/"]);

    // Reject openExternalUrl -> shows selectable copy-link fallback without query/fragment!
    globalThis.__failOpenUrl = true;
    const healthBtn = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open Order Up Health");
    await act(async () => { healthBtn.props.onPress(); await Promise.resolve(); await Promise.resolve(); });
    assert.match(textContent(tree.toJSON()), /Could not open link\. Copy URL: https:\/\/order-up\.example\/ops\/health/);
    assert.doesNotMatch(textContent(tree.toJSON()), /token=secret|#frag/);
  } finally {
    globalThis.__failOpenUrl = false;
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }

  // 3. Pinned host with loopback webUrl (http://127.0.0.1:8741/) is rejected and falls back to standalone sidebar!
  orderUpSnap = { reachable: true, webUrl: "http://127.0.0.1:8741/", summary: { needsYouCount: 0, hostAlias: "lab", fleetEnabled: false } };
  const setupLoopback = setupPlugin({
    rpcHandler: async (name) => {
      if (name === "channels.catchup.state") {
        return { checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: orderUpSnap };
      }
      throw new Error(`Unexpected ${name}`);
    },
  });
  let treeLoop = null;
  try {
    const ScreenLoop = setupLoopback.screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      treeLoop = create(React.createElement(ScreenLoop, {
        theme,
        host: { id: "h1", label: "host" },
        layout: { compact: true, platform: "ios" },
        params: {},
      }));
    });
    await act(async () => { await Promise.resolve(); });
    assert.equal(
      treeLoop.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Open Order Up engineering dashboard"),
      undefined,
      "loopback webUrl must not render external Order Up link",
    );
    const engBtnLoop = treeLoop.root.findAllByType("Pressable").find((p) => /Engineering/.test(textContent(p)));
    await act(async () => { engBtnLoop.props.onPress(); });
    const loopText = textContent(treeLoop.toJSON());
    assert.match(
      loopText,
      /Open order up from the Paseo sidebar for Builder, Health, Evals, Providers, and Fleet/,
    );
    assert.doesNotMatch(loopText, /Builder ↗|127\.0\.0\.1/);
  } finally {
    if (treeLoop) await act(async () => { treeLoop.unmount(); });
    setupLoopback.stop();
  }
});

test("LAB-487 client rendering: sourceOfTruth, Show/Ask/Unstick blocks, no duplicate controls, blocking check suppression, absent-block parity, and zero new RPCs", { timeout: 10_000 }, async () => {
  const blockedRoot = hex(0x701);
  const guestChannel = "33333333-3333-4333-8333-333333333333";
  const guestRoot = hex(0x702);
  const unmatchedRoot = hex(0x703);
  const readyRoot = hex(2);
  const askRoot = hex(1);

  const actSnap = makeActivity();
  actSnap.channels[0].threads[0].recentReplies = [
    {
      id: hex(0x710),
      at: nowSecs - 120,
      author: { pubkey: hex(101), name: "Forger" },
      preview: "Option B saves $4k/yr — Bearer secretToken9999 /home/alice/key",
    },
  ];
  actSnap.channels[0].threads.push({
    root: blockedRoot,
    messages: 2,
    people: ["You", "Forger"],
    starter: { pubkey: viewer, name: "You" },
    participants: [{ pubkey: viewer, name: "You" }],
    openable: true,
    lastAt: nowSecs - 90,
    lastAuthor: "Forger",
    lastPreview: "Waiting on policy decision",
    rootPreview: "Vendor policy block",
    agents: [
      {
        pubkey: hex(101),
        name: "Forger",
        owner: { pubkey: viewer, name: "You" },
        state: "blocked",
        reason: "Need sign-off",
        source: "summary",
        at: nowSecs - 90,
        text: "Blocked on legal review",
      },
    ],
  });
  actSnap.channels.push({
    directory: "guest",
    path: "/workspaces/guest",
    channel: guestChannel,
    name: "guest-room",
    canPost: false,
    people: ["You", "Forger"],
    threads: [
      {
        root: guestRoot,
        messages: 2,
        people: ["You", "Forger"],
        starter: { pubkey: hex(101), name: "Forger" },
        participants: [{ pubkey: hex(101), name: "Forger" }],
        openable: true,
        lastAt: nowSecs - 80,
        lastAuthor: "Forger",
        lastPreview: "Confidential guest text must not render",
        rootPreview: "Guest notice",
        agents: [
          {
            pubkey: hex(101),
            name: "Forger",
            owner: { pubkey: viewer, name: "You" },
            state: "needs-you",
            reason: "",
            source: "summary",
            at: nowSecs - 80,
            text: "Private prompt",
          },
        ],
      },
    ],
  });

  const inboxSnap = {
    status: "live",
    error: null,
    supported: true,
    items: [
      {
        type: "thread",
        channel: opsChannel,
        root_id: unmatchedRoot,
        latest_event_id: hex(0x720),
        latest_event_time: nowSecs - 50,
        mentioning_author: hex(0x999),
        mentioned_key: viewer,
        preview: "Older channel mention",
        unread: true,
        owner_mention: {
          event_id: hex(0x721),
          event_time: nowSecs - 50,
          author: hex(0x999),
          preview: "@You check older launch thread",
          unread: true,
        },
      },
    ],
  };

  const openedScreens = [];
  const openedAgents = [];
  const calls = [];
  const screens = new Map();
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem() {
      return () => {};
    },
    openScreen(req) {
      openedScreens.push(req);
    },
    rpc(contract, input) {
      const parsed = contract.input.parse(input);
      calls.push({ name: contract.name, input: parsed });
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      if (contract.name === "thread.open") {
        return Promise.resolve({ agentId: `agent-${parsed.root}`, imported: false });
      }
      return Promise.reject(new Error(`Unexpected RPC ${contract.name}`));
    },
  };
  const stop = contributeCatchupBoard(client, () => actSnap, () => inboxSnap);

  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: false, platform: "web" },
          navigation: {
            openAgent: (agentId) => openedAgents.push(agentId),
            openScreen: (req) => openedScreens.push(req),
          },
          params: {},
        }),
      );
    });
    await act(async () => { await Promise.resolve(); });

    const renderedText = textContent(tree.toJSON());
    // 1. Source of Truth renders scrubbed excerpt (no secrets/host paths/64-hex pubkeys).
    assert.match(renderedText, /#ops reply · Forger/);
    assert.match(renderedText, /Bearer \[redacted\]/);
    assert.match(renderedText, /\[path\]/);
    assert.doesNotMatch(renderedText, /secretToken9999|\/home\/alice|Confidential guest text|Private prompt|Guest notice/);
    assert.doesNotMatch(renderedText, new RegExp(hex(0x999)));

    // 2. Typed blocks render on needs_you cards (Show, Ask, Unstick, Guest static access Unstick).
    const askCardNode = tree.root.findAllByProps({ testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${askRoot}` })[0];
    assert.ok(askCardNode, "ask card rendered");
    assert.equal(askCardNode.findAllByProps({ testID: "gk-catchup-source-of-truth" }).length, 1);
    assert.equal(askCardNode.findAllByProps({ testID: "gk-catchup-show-evidence" }).length, 1);
    assert.equal(askCardNode.findAllByProps({ testID: "gk-catchup-ask-ask-respond" }).length, 1);
    // No duplicate "Open thread" buttons and no ✓ Checked button on blocking cards.
    const askOpenButtons = askCardNode.findAllByType("Pressable").filter((p) => p.props.accessibilityLabel === "Open thread for Q1 vendor renewal");
    assert.equal(askOpenButtons.length, 1, "Ask block suppresses duplicate Row-5 Open thread button");
    assert.equal(askCardNode.findAllByType("Pressable").filter((p) => /Mark .* checked/.test(p.props.accessibilityLabel ?? "")).length, 0);

    // Clicking Open thread on blocking card opens the thread WITHOUT calling channels.catchup.check!
    await act(async () => {
      askOpenButtons[0].props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(openedAgents, [{ agentId: `agent-${askRoot}` }]);
    assert.equal(calls.filter((c) => c.name === "channels.catchup.check").length, 0, "blocking card must never auto-check");

    // 3. Blocked card renders Unstick (decision) with single Open thread button.
    const blockedCardNode = tree.root.findAllByProps({ testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${blockedRoot}` })[0];
    assert.ok(blockedCardNode);
    assert.equal(blockedCardNode.findAllByProps({ testID: "gk-catchup-unstick-unstick-blocked" }).length, 1);
    assert.equal(
      blockedCardNode.findAllByType("Pressable").filter((p) => p.props.accessibilityLabel === "Open thread for Vendor policy block").length,
      1,
    );

    // 4. Guest card suppresses title preview, receipt, and sourceOfTruth across the ENTIRE rendered card; renders only static access Unstick.
    const guestCardNode = tree.root.findAllByProps({ testID: `gk-catchup-card-v1:${viewer}:${guestChannel}:${guestRoot}` })[0];
    assert.ok(guestCardNode);
    assert.equal(guestCardNode.findAllByProps({ testID: "gk-catchup-source-of-truth" }).length, 0);
    const guestBlockNodes = guestCardNode.findAllByProps({ testID: "gk-catchup-unstick-unstick-access" });
    assert.equal(guestBlockNodes.length, 1);
    const fullGuestText = textContent(guestCardNode);
    assert.doesNotMatch(fullGuestText, /Confidential|Private prompt|Guest notice/);
    assert.match(fullGuestText, /#guest-room thread/);
    assert.match(fullGuestText, /Read-only access in this channel/);

    // 5. Unmatched mention card renders single Open Mentions button via Ask block (no duplicate Row-5 Open Mentions).
    const mentionCardNode = tree.root.findAllByProps({ testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${unmatchedRoot}` })[0];
    assert.ok(mentionCardNode);
    const mentionOpenButtons = mentionCardNode.findAllByType("Pressable").filter((p) => p.props.accessibilityLabel === "Open Mentions for Older channel mention");
    assert.equal(mentionOpenButtons.length, 1, "no duplicate Open Mentions button");
    await act(async () => { mentionOpenButtons[0].props.onPress(); });
    assert.equal(openedScreens.length, 1);

    // 6. An informational card has no blocks or check action.
    const readyCardNode = tree.root.findAllByProps({ testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${readyRoot}` })[0];
    assert.ok(readyCardNode);
    assert.equal(readyCardNode.findAllByProps({ testID: "gk-catchup-source-of-truth" }).length, 0);
    assert.equal(readyCardNode.findAllByProps({ testID: "gk-catchup-blocks" }).length, 0);
    assert.equal(
      readyCardNode.findAllByType("Pressable").filter((p) => p.props.accessibilityLabel === "Mark Board deck memo checked").length,
      0,
    );

    // 7. Zero new/unexpected RPCs issued (only initial state + explicit thread.open), and sanitizeLinkForDisplay rejects loopback hosts.
    assert.deepEqual(
      calls.map((c) => c.name),
      ["channels.catchup.state", "thread.open"],
    );
    assert.equal(sanitizeLinkForDisplay("http://127.0.0.1:8741/pass?tok=1"), null);
    assert.equal(sanitizeLinkForDisplay("http://localhost:8741/pass"), null);
    assert.equal(sanitizeLinkForDisplay("https://example.com/pr/1?tok=1#top"), "https://example.com/pr/1");
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("LAB-487 client valid->missing viewer transition: drops matched/unmatched mentions, previews, sourceOfTruth, blocks, and actions immediately", { timeout: 10_000 }, async () => {
  const matchedRoot = hex(0x751);
  const unmatchedRoot = hex(0x752);
  const listeners = new Set();
  const makeLiveSnap = (viewerValue) => ({
    status: "live",
    marker: { epoch: "ep-viewer-drop", sequence: 1 },
    refreshedAt: nowMs,
    error: null,
    viewer: viewerValue,
    channels: [
      {
        directory: "ops",
        path: "/workspaces/ops",
        channel: opsChannel,
        name: "ops",
        canPost: true,
        people: ["You", "Forger"],
        threads: [
          {
            root: matchedRoot,
            messages: 2,
            people: ["You", "Forger"],
            starter: { pubkey: hex(101), name: "Forger" },
            participants: [{ pubkey: hex(101), name: "Forger" }],
            openable: true,
            lastAt: nowSecs - 60,
            lastAuthor: "Forger",
            lastPreview: "Sensitive matched preview text",
            rootPreview: "Sensitive matched title",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                reason: "",
                source: "summary",
                at: nowSecs - 60,
                text: "Sensitive agent prompt",
              },
            ],
          },
        ],
      },
    ],
  });
  let currentActivity = makeLiveSnap(viewer);
  const useLiveActivity = () =>
    React.useSyncExternalStore(
      (cb) => {
        listeners.add(cb);
        return () => listeners.delete(cb);
      },
      () => currentActivity,
      () => currentActivity,
    );
  const pushActivity = (next) => {
    currentActivity = next;
    for (const fn of listeners) fn();
  };

  const liveInbox = {
    status: "live",
    error: null,
    supported: true,
    items: [
      {
        type: "thread",
        channel: opsChannel,
        root_id: matchedRoot,
        latest_event_id: hex(0x761),
        latest_event_time: nowSecs - 30,
        mentioning_author: hex(101),
        mentioned_key: viewer,
        preview: "Sensitive matched mention",
        unread: true,
        owner_mention: {
          event_id: hex(0x762),
          event_time: nowSecs - 30,
          author: hex(101),
          preview: "@You approve matched wire transfer",
          unread: true,
        },
      },
      {
        type: "thread",
        channel: opsChannel,
        root_id: unmatchedRoot,
        latest_event_id: hex(0x763),
        latest_event_time: nowSecs - 20,
        mentioning_author: hex(101),
        mentioned_key: viewer,
        preview: "Sensitive unmatched mention",
        unread: true,
        owner_mention: {
          event_id: hex(0x764),
          event_time: nowSecs - 20,
          author: hex(101),
          preview: "@You approve unmatched wire transfer",
          unread: true,
        },
      },
    ],
  };

  const screens = new Map();
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem() {
      return () => {};
    },
    openScreen() {},
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      return Promise.reject(new Error(`Unexpected RPC ${contract.name}`));
    },
  };
  const stop = contributeCatchupBoard(client, useLiveActivity, () => liveInbox);
  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: false, platform: "web" },
          navigation: { openAgent: () => {} },
          params: {},
        }),
      );
    });
    await act(async () => { await Promise.resolve(); });

    // Valid viewer control: both matched and unmatched mentions render sourceOfTruth, blocks, and actions.
    const beforeText = textContent(tree.toJSON());
    assert.match(beforeText, /approve matched wire transfer/);
    assert.match(beforeText, /approve unmatched wire transfer/);
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-source-of-truth" }).length, 2);
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-blocks" }).length, 2);

    // Transition valid -> null viewer while status:"live" and canPost:true remain set:
    // all sensitive previews, receipts, sourceOfTruth, blocks/prompts, and card action buttons disappear!
    await act(async () => {
      pushActivity(makeLiveSnap(null));
    });
    const afterNullText = textContent(tree.toJSON());
    assert.doesNotMatch(
      afterNullText,
      /Sensitive|wire transfer|Open thread|Open Mentions|✓ Checked/,
    );
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-source-of-truth" }).length, 0);
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-blocks" }).length, 0);
    const matchedNodeAfterNull = tree.root.findAllByProps({
      testID: `gk-catchup-card-thread:${opsChannel}:${matchedRoot}`,
    })[0];
    assert.ok(matchedNodeAfterNull, "matched thread card still mounts with neutralized metadata");
    assert.equal(matchedNodeAfterNull.findAllByType("Pressable").length, 0, "zero action buttons on unverified-viewer card");

    // Transition -> malformed viewer stays fail-closed as well.
    await act(async () => {
      pushActivity(makeLiveSnap("not-hex-viewer"));
    });
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-source-of-truth" }).length, 0);
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-blocks" }).length, 0);
    assert.doesNotMatch(textContent(tree.toJSON()), /Sensitive|wire transfer|Open thread|Open Mentions|✓ Checked/);
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("an older open in flight never replaces a newer seen result on screen", async (t) => {
  const key = "v1:viewer:channel:root";
  const seen = "s1:viewer:channel:root";
  const newer = `result:summary:${"b".repeat(64)}`;
  const store = createBoardClientStore({
    rpc: (contract) => contract === contracts.catchupState
      ? Promise.resolve({ checked: { [seen]: 2000 }, watermarks: { [seen]: newer }, updatedAt: 2000, orderUp: null })
      : new Promise(() => {}),
  });
  t.after(() => store.dispose());
  store.subscribe(() => {});
  await new Promise((resolve) => setImmediate(resolve));
  for (const activityMs of [2000, 1000]) {
    void store.check({ key, channel: "channel", root: "root", activityMs, watermarkId: `result:summary:${"a".repeat(64)}` });
    assert.equal(store.getSnapshot().effective.watermarks[seen], newer);
    assert.equal(store.getSnapshot().effective.checked[seen], 2000);
  }
});

test("Engineering drill-down renders Order Up Expediter status without polluting workspace sidebar counts", { timeout: 10_000 }, async () => {
  const emptyActivity = {
    status: "live",
    marker: { epoch: "epoch-exp", sequence: 1 },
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
        threads: [],
      },
    ],
  };
  const emptyInbox = { status: "live", error: null, supported: true, items: [] };
  const makeHarness = (expediter) => {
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
      rpc: async (contract) => {
        if (contract.name === "channels.catchup.state") {
          return contracts.catchupStateSnapshot.parse({
            checked: {},
            watermarks: {},
            updatedAt: nowMs,
            orderUp: {
              reachable: true,
              webUrl: "https://order-up.example",
              summary: {
                needsYouCount: 2,
                hostAlias: "lab",
                fleetEnabled: false,
                expediter,
              },
            },
          });
        }
        return {};
      },
    };
    const stop = contributeCatchupBoard(client, () => emptyActivity, () => emptyInbox);
    return { screens, sidebarItems, stop };
  };

  // 1. Healthy shadow mode renders mode, scope boundary, and aggregate counts while sidebar stays clean ("Channels").
  const shadow = makeHarness({
    mode: "shadow",
    corrupt: false,
    pendingProposalsCount: 2,
    driveCounts: { driving: 3, waitingExternal: 4, needsOwner: 1, done: 8, parked: 0 },
  });
  let tree;
  let sidebarTree;
  try {
    const Screen = shadow.screens.get(BOARD_SCREEN).Component;
    const Sidebar = shadow.sidebarItems.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1" },
          layout: { compact: false },
          navigation: { navigate: () => {} },
        }),
      );
      sidebarTree = create(
        React.createElement(Sidebar, {
          openScreen: () => {},
          currentScreen: null,
          host: { id: "h1" },
        }),
      );
    });
    const sidebarRow = sidebarTree.root.findByType("SidebarRow");
    assert.equal(sidebarRow.props.label, "Channels", "Order Up Expediter must not pollute workspace sidebar counts");

    const engToggle = tree.root
      .findAllByType("Pressable")
      .find((node) => /Engineering/.test(textContent(node)));
    assert.ok(engToggle, "Engineering toggle rendered");
    await act(async () => {
      engToggle.props.onPress();
    });

    const expCard = tree.root.findByProps({ testID: "gk-engineering-expediter" });
    const rendered = textContent(expCard);
    assert.match(rendered, /Order Up Expediter \(shadow\)/);
    assert.match(rendered, /Keeps active work moving · Status & follow-ups only — start new work in a workspace thread/);
    assert.match(rendered, /3 driving · 4 waiting · 1 need attention · 0 parked · 2 shadow proposals/);
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    if (sidebarTree) await act(async () => { sidebarTree.unmount(); });
    shadow.stop();
  }

  // 2. Partial healthy shadow summary (driveCounts: null, pendingProposalsCount > 0) still renders proposal total.
  const partialShadow = makeHarness({
    mode: "shadow",
    corrupt: false,
    pendingProposalsCount: 1,
    driveCounts: null,
  });
  let partialTree;
  try {
    const Screen = partialShadow.screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      partialTree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1" },
          layout: { compact: false },
          navigation: { navigate: () => {} },
        }),
      );
    });
    const engToggle = partialTree.root
      .findAllByType("Pressable")
      .find((node) => /Engineering/.test(textContent(node)));
    assert.ok(engToggle, "Engineering toggle rendered for partial shadow summary");
    await act(async () => {
      engToggle.props.onPress();
    });
    const expText = textContent(partialTree.root.findByProps({ testID: "gk-engineering-expediter" }));
    assert.match(expText, /Order Up Expediter \(shadow\)/);
    assert.match(expText, /1 shadow proposal/);
    assert.doesNotMatch(expText, /driving ·/);
  } finally {
    if (partialTree) await act(async () => { partialTree.unmount(); });
    partialShadow.stop();
  }

  // 3. Corrupt ledger renders safe fixed label with no counts or proposals.
  const corrupt = makeHarness({
    mode: "shadow",
    corrupt: true,
    pendingProposalsCount: 0,
    driveCounts: null,
  });
  let corruptTree;
  try {
    const Screen = corrupt.screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      corruptTree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1" },
          layout: { compact: false },
          navigation: { navigate: () => {} },
        }),
      );
    });
    const engToggle = corruptTree.root
      .findAllByType("Pressable")
      .find((node) => /Engineering/.test(textContent(node)));
    assert.ok(engToggle, "Engineering toggle rendered for corrupt ledger");
    await act(async () => {
      engToggle.props.onPress();
    });
    const expText = textContent(corruptTree.root.findByProps({ testID: "gk-engineering-expediter" }));
    assert.match(expText, /Order Up Expediter · corrupt ledger/);
    assert.doesNotMatch(expText, /driving ·/);
    assert.doesNotMatch(expText, /proposal/);
  } finally {
    if (corruptTree) await act(async () => { corruptTree.unmount(); });
    corrupt.stop();
  }
});

test("the activity schema keeps the roster facts the Board needs", async () => {
  const root = hex(1), agent = hex(2), summaryId = hex(3), at = nowSecs - 60;
  const events = [
    { id: root, pubkey: viewer, kind: 9, created_at: nowSecs - 600, content: "Release", tags: [["h", opsChannel]] },
    { id: summaryId, pubkey: agent, kind: 9, created_at: at, content: "Done", tags: [["h", opsChannel],
      ["e", root, "", "reply"], ["auth", hex(9), "", "f".repeat(128)], ["buzz-progress", "1", "stopped", ""]] },
  ];
  const exec = async (_command, args) => {
    const line = args.join(" ");
    const out = line.startsWith("paseo workspace list") ? { workspaces: [{ directory: "ops", channel: opsChannel }], shared: [] }
      : line.startsWith("paseo workspace activity") ? { channel: opsChannel, owners: [{ owner: viewer, public: true }] }
      : line.startsWith("--format json paseo speakers") ? [{ id: summaryId, agent: true, owner: viewer }]
      : line.startsWith("--format json messages get") ? events : [];
    return { code: 0, stdout: JSON.stringify(out) };
  };
  const feed = createActivity({ owner: viewer, exec, now: () => nowMs, home: dir });
  await feed.refresh();
  const snapshot = feed.current();
  await feed.close();
  const sent = snapshot.channels[0].threads[0].agentFacts;
  assert.equal(sent.latest.summaryId, summaryId);
  assert.deepEqual(contracts.activitySnapshot.parse(snapshot).channels[0].threads[0].agentFacts, sent);
});

test("linked server reads, the app projection and the Board keep another viewer's decision out", async () => {
  const other = hex(0xb);
  const now = Date.now();
  const secs = Math.floor(now / 1000);
  const updated = new Date(now - 60_000).toISOString();
  const routes = [["mine", viewer], ["theirs", other]].map(([name, assignee], n) => ({
    parentId: name, childId: `child-${name}`, channel: opsChannel, root: hex(n + 1), handoffId: hex(n + 11),
    runId: `22222222-2222-4222-8222-22222222222${n}`, attempt: 1, revision: 1, updated, goal: `Goal ${name}`,
    open: false, stage: "needs_you", decision: { id: `decision-${name}`, assignee, question: `Question for ${name}?` },
  }));
  const activity = { status: "live", viewer, refreshedAt: now, marker: { epoch: "ep-1", sequence: 1 },
    channels: [{ channel: opsChannel, directory: "ops", name: "ops", canPost: true, threads: routes.map(({ root }) => ({
      root, lastAt: secs - 60, openable: true, messages: 1, starter: { pubkey: viewer }, agents: [],
      rootPreview: "Thread", recentReplies: [],
    })) }] };
  const linked = createLinkedRuns({
    owner: viewer, feed: { current: () => activity }, env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    read: async () => JSON.stringify({ version: 1, viewer, expiresAt: now + 60_000, links: routes }),
    cli: async (args) => ({ code: 0, stdout: JSON.stringify({ allowed: true, owner: viewer, channel: opsChannel,
      request: args.at(-1).slice("--request=".length) }) }),
    speakers: { freshScope: async (parentId) => ({ channel: opsChannel,
      root: routes.find((row) => row.parentId === parentId).root }) },
    request: async (url) => {
      const run = routes.find((row) => url.endsWith(row.runId));
      return Response.json({ run: { id: run.runId, stage: run.stage, attempt: 1, updated } });
    },
  });
  const reads = await Promise.all(routes.map(async ({ parentId, root }) => {
    const input = { parentId, channel: opsChannel, root, generation: 0 };
    return { ...input, read: await linked(input) };
  }));
  const { linkedBindings } = projectVerifiedBoardLinks({ activity, reads, nowSecs: secs, getActivity: () => activity,
    isStillMounted: () => true, currentGeneration: () => 0 });
  const model = buildGhostKitchenCatchupBoard({ activity, inbox: { status: "live", items: [] }, linkedBindings,
    catchupState: { checked: {} }, nowMs: now, localDayStartMs: now - 7_200_000 });
  assert.deepEqual(model.byBucket.needs_you.map((card) => card.root), [routes[0].root]);
  assert.deepEqual(model.byBucket.in_progress.map((card) => card.root), [routes[1].root]);
  assert.ok(!model.buckets.includes("ready_to_check"));
  assert.ok(!JSON.stringify(model).includes("Question for theirs?"));
});

test("closed unmerged PR projects as cancelled in Done without exposing review or merge actions", async () => {
  const now = Date.now();
  const secs = Math.floor(now / 1000);
  const updated = new Date(now - 60_000).toISOString();
  const head = "f".repeat(40);
  const routes = [
    {
      parentId: "closed-review", childId: "child-closed-review", channel: opsChannel, root: hex(21),
      handoffId: hex(31), runId: "22222222-2222-4222-8222-222222222231", attempt: 1, revision: 2, updated,
      goal: "Closed review PR", open: true, stage: "closed", outcome: "Closed without merging",
      prUrl: "https://github.com/example/demo/pull/41",
      review: { state: "closed", merged: false, assignee: viewer, action: "review", head, requestId: "req-41" },
    },
    {
      parentId: "closed-merge", childId: "child-closed-merge", channel: opsChannel, root: hex(22),
      handoffId: hex(32), runId: "22222222-2222-4222-8222-222222222232", attempt: 1, revision: 2, updated,
      goal: "Closed merge PR", open: false, stage: "closed", outcome: "Closed without merging",
      prUrl: "https://github.com/example/demo/pull/42",
      review: { state: "closed", merged: false, assignee: viewer, action: "merge", head, requestId: "req-42" },
    },
  ];
  const activity = { status: "live", viewer, refreshedAt: now, marker: { epoch: "ep-closed", sequence: 1 },
    channels: [{ channel: opsChannel, directory: "ops", name: "ops", canPost: true, threads: routes.map(({ root }) => ({
      root, lastAt: secs - 60, openable: true, messages: 1, starter: { pubkey: viewer }, agents: [],
      rootPreview: "Closed PR thread", recentReplies: [],
    })) }] };
  const linked = createLinkedRuns({
    owner: viewer, feed: { current: () => activity }, env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    read: async () => JSON.stringify({ version: 1, viewer, expiresAt: now + 60_000, links: routes }),
    cli: async (args) => ({ code: 0, stdout: JSON.stringify({ allowed: true, owner: viewer, channel: opsChannel,
      request: args.at(-1).slice("--request=".length) }) }),
    speakers: { freshScope: async (parentId) => ({ channel: opsChannel,
      root: routes.find((row) => row.parentId === parentId).root }) },
    request: async (url) => {
      const run = routes.find((row) => url.endsWith(row.runId));
      return Response.json({ run: { id: run.runId, stage: run.stage, attempt: 1, updated } });
    },
  });
  const reads = await Promise.all(routes.map(async ({ parentId, root }) => {
    const input = { parentId, channel: opsChannel, root, generation: 0 };
    return { ...input, read: await linked(input) };
  }));
  const { linkedBindings } = projectVerifiedBoardLinks({ activity, reads, nowSecs: secs, getActivity: () => activity,
    isStillMounted: () => true, currentGeneration: () => 0 });
  assert.deepEqual(linkedBindings.map((b) => [b.state, b.prOpenUnmerged]), [["cancelled", false], ["cancelled", false]]);
  const model = buildGhostKitchenCatchupBoard({ activity, inbox: { status: "live", items: [] }, linkedBindings,
    catchupState: { checked: {} }, nowMs: now, localDayStartMs: now - 7_200_000 });
  assert.deepEqual(model.byBucket.done_today.map((card) => card.root).sort(), routes.map((r) => r.root).sort());
  assert.ok(!model.buckets.includes("ready_to_check"));
  assert.equal(model.byBucket.needs_you.length, 0);
  assert.equal(model.byBucket.in_progress.length, 0);
  for (const card of model.byBucket.done_today) {
    assert.equal(card.driveState, "done");
    assert.doesNotMatch(card.statusLine, /^(Review|Decide on merge) PR #/);
  }
});
