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
import {
  buildGhostKitchenCatchupBoard,
  cleanReceiptText,
  deriveCardTiming,
  scopedThreadCheckKey,
} from "./channels/shared/catchup-board.mjs";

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
    const Sidebar = sidebarItems.get(BOARD_SCREEN).Component;
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      sideTree = create(React.createElement(Sidebar, { openScreen: () => {}, currentScreen: null, theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" } }));
      tree = create(React.createElement(Screen, { theme, host: { id: "h1", label: "host" }, layout: { compact: true, platform: "ios" }, navigation: { openAgent: () => {} }, params: {} }));
    });
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you · 1 ready");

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

    // Switch to Done pill and click Reopen -> sidebar immediately reflects `1 ready` again!
    const doneTab = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel?.startsWith("Done,"));
    await act(async () => { doneTab.props.onPress(); });
    const reopenBtn = tree.root.findAllByType("Pressable").find((p) => p.props.accessibilityLabel === "Move Board deck memo back to Ready to check");
    assert.ok(reopenBtn);
    await act(async () => { await reopenBtn.props.onPress(); });
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you · 1 ready");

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
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you · 1 ready");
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
        watermarks: reviewTokens(twoReadyActivity),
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
    assert.match(textContent(tree2.toJSON()), /NEEDS YOU1/);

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
    assert.match(textContent(treeA.toJSON()), /READY TO CHECK2/);
    assert.match(textContent(treeA.toJSON()), /DONE TODAY0/);

    // check#1 resolves -> MUST NOT flip Card A back to Done, and now uncheck#1 fires!
    await act(async () => {
      check1.resolve({ key: keyA, checkedAtMs: (nowSecs - 90) * 1000, watermarkId: reviewTokens(twoReadyActivity)[keyA] });
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.deepEqual(rpcOrder, ["check#1", "uncheck#1"]);
    assert.match(textContent(treeA.toJSON()), /READY TO CHECK2/);
    assert.match(textContent(treeA.toJSON()), /DONE TODAY0/);

    // uncheck#1 resolves -> Card A stays unchecked in Ready to check!
    await act(async () => {
      uncheck1.resolve({ key: keyA, removed: true });
      await Promise.resolve();
    });
    assert.match(textContent(treeA.toJSON()), /READY TO CHECK2/);
    assert.match(textContent(treeA.toJSON()), /DONE TODAY0/);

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
    assert.match(textContent(treeA.toJSON()), /DONE TODAY1/);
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
    assert.match(textContent(treeB.toJSON()), /READY TO CHECK1/);
    assert.match(textContent(treeB.toJSON()), /DONE TODAY1/);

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
    assert.match(textContent(treeB.toJSON()), /READY TO CHECK1/);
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
    assert.match(rendered, /1 stopped · oldest waiting/);
    assert.match(rendered, /NEEDS YOU1/);
    assert.match(rendered, /IN PROGRESS1/);
    assert.match(rendered, /Approve staging DB migration\?/);
    assert.doesNotMatch(rendered, /SECRET_OTHER_VIEWER_QUESTION/);
    assert.equal(sideTree.root.findByType("SidebarRow").props.label, "Board · 1 needs you · 1 working");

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
    assert.match(textContent(realTree.toJSON()), /READY TO CHECK1/);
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
    assert.match(textContent(realTree.toJSON()), /READY TO CHECK0/);
    assert.match(textContent(realTree.toJSON()), /DONE TODAY1/);

    // Fresh remount readback -> stays in Done today!
    await remount();
    assert.match(textContent(realTree.toJSON()), /READY TO CHECK0/);
    assert.match(textContent(realTree.toJSON()), /DONE TODAY1/);

    // Temporary linked-read outage (`linkedBindings: null`) -> MUST NOT resurrect checked card!
    linkedOutage = true;
    await remount();
    assert.doesNotMatch(textContent(realTree.toJSON()), /ready to check/i);
    assert.match(textContent(realTree.toJSON()), /DONE TODAY1/);

    // Linked read recovers with the EXACT SAME linked completion -> stays in Done today!
    linkedOutage = false;
    await remount();
    assert.match(textContent(realTree.toJSON()), /READY TO CHECK0/);
    assert.match(textContent(realTree.toJSON()), /DONE TODAY1/);

    // Incidental updates cannot restore a checked review. A new head can.
    linkedCompletedIso = new Date((nowSecs - 60) * 1000).toISOString();
    linkedOutcomeText = "Follow-up verification succeeded";
    await remount();
    assert.match(textContent(realTree.toJSON()), /READY TO CHECK0/);
    reviewHead = "b";
    await remount();
    assert.match(textContent(realTree.toJSON()), /READY TO CHECK1/);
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
    assert.match(textContent(realTree.toJSON()), /DONE TODAY1/, "unchanged Phase A checked thread must stay Done today");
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

  // 1. Healthy shadow mode renders mode, scope boundary, and aggregate counts while sidebar stays clean ("Board").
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
    assert.equal(sidebarRow.props.label, "Board", "Order Up Expediter must not pollute workspace sidebar counts");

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

function timedReviewFixture(activity, updatedAtByRoot = {}, head = "a") {
  const base = reviewFixture(activity, head);
  return {
    ...base,
    linkedBindings: base.linkedBindings.map((binding) =>
      Object.hasOwn(updatedAtByRoot, binding.root)
        ? { ...binding, updatedAt: updatedAtByRoot[binding.root] }
        : binding,
    ),
  };
}

test("client rendering: Andon pulse, Process-vs-Wait timing, and catchup loadError disables ✓ Checked until Retry succeeds", { timeout: 10_000 }, async () => {
  let failState = true;
  let stateCalls = 0;
  let checkCalls = 0;
  const agingRoot = hex(501);
  const agingActivity = {
    status: "live",
    marker: { epoch: "ep-1", sequence: 2 },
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
            root: agingRoot,
            messages: 2,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            startedAt: nowSecs - (3 * 3600 + 15 * 60),
            lastAt: nowSecs - 3 * 3600,
            lastAuthor: hex(101),
            lastPreview: "PR ready 3h ago",
            rootPreview: "Aging review PR",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: nowSecs - 3 * 3600,
                text: "PR ready for review.",
              },
            ],
          },
        ],
      },
    ],
  };
  const agingLinked = timedReviewFixture(agingActivity, {
    [agingRoot]: new Date(nowMs - 3 * 3600_000).toISOString(),
  });
  const tokens = reviewTokens(agingActivity);

  const screens = new Map();
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem() {
      return () => {};
    },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        stateCalls += 1;
        if (failState) return Promise.reject(new Error("Catchup state offline"));
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      if (contract.name === "channels.catchup.check") {
        checkCalls += 1;
        const key = scopedThreadCheckKey(viewer, opsChannel, agingRoot);
        return Promise.resolve({ key, checkedAtMs: (nowSecs - 3 * 3600) * 1000, watermarkId: tokens[key] });
      }
      if (contract.name === "thread.open") {
        return Promise.resolve({ agentId: "ag-501" });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const stop = contributeCatchupBoard(client, () => agingActivity, () => inboxLive, () => agingLinked);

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

    // 1. Desktop Andon pulse + honest waiting timing (no fake work/split bar from thread root startedAt).
    const pulseNodes = tree.root.findAllByProps({ testID: "gk-catchup-andon-pulse" });
    assert.equal(pulseNodes.length, 1);
    assert.match(textContent(pulseNodes[0]), /oldest waiting 3h/);
    const timingNodes = tree.root.findAllByProps({ testID: "gk-catchup-card-timing" });
    assert.equal(timingNodes.length, 1);
    assert.equal(textContent(timingNodes[0]), "waiting 3h");
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-timing-bar" }).length, 0);

    // 2. When initial catchup.state fails (`loadError` !== null), error banner shows Retry and ✓ Checked is disabled.
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-error-banner" }).length, 1);
    const checkBtnDisabled = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Mark Aging review PR checked");
    assert.ok(checkBtnDisabled);
    assert.equal(checkBtnDisabled.props.disabled, true);
    await act(async () => {
      checkBtnDisabled.props.onPress();
      await Promise.resolve();
    });
    assert.equal(checkCalls, 0, "✓ Checked must not fire RPC while catch-up state load failed");

    // 2b. Opening the thread while initial catchup.state failed MUST NOT auto-check or clear the loadError banner!
    const openBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open thread for Aging review PR");
    assert.ok(openBtn);
    await act(async () => {
      openBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(checkCalls, 0, "openThread must not auto-check while catch-up state load failed");
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-error-banner" }).length, 1, "loadError banner stays visible after openThread");

    // 3. Tapping Retry refreshes catchup.state, clears the banner, and re-enables ✓ Checked!
    failState = false;
    const retryBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Retry loading catch-up state");
    assert.ok(retryBtn);
    await act(async () => {
      retryBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(stateCalls, 2);
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-error-banner" }).length, 0);
    const checkBtnEnabled = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Mark Aging review PR checked");
    assert.equal(checkBtnEnabled?.props.disabled, false);
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("mid-session poll failure blocks Checked, Reopen, and delayed Open auto-ack across failure+Retry (preserving navigation) until Retry succeeds", { timeout: 10_000 }, async () => {
  const readyRoot = hex(511);
  const doneRoot = hex(512);
  const doneKey = scopedThreadCheckKey(viewer, opsChannel, doneRoot);
  const readyKey = scopedThreadCheckKey(viewer, opsChannel, readyRoot);
  const doneAtMs = (nowSecs - 600) * 1000;

  let failState = false;
  let stateCalls = 0;
  let checkCalls = 0;
  let uncheckCalls = 0;
  let openCalls = 0;
  let deferredOpen = null;
  const openedAgents = [];

  const snap = {
    status: "live",
    marker: { epoch: "ep-1", sequence: 3 },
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
            root: readyRoot,
            messages: 2,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: nowSecs - 1800,
            lastAuthor: hex(101),
            lastPreview: "Ready item waiting",
            rootPreview: "Ready item",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: nowSecs - 1800,
                text: "Finished ready item.",
              },
            ],
          },
          {
            root: doneRoot,
            messages: 2,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: nowSecs - 600,
            lastAuthor: hex(101),
            lastPreview: "Already checked item",
            rootPreview: "Done item",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: nowSecs - 600,
                text: "Done item summary.",
              },
            ],
          },
        ],
      },
    ],
  };
  const snapLinked = timedReviewFixture(snap, {
    [readyRoot]: new Date(nowMs - 1800_000).toISOString(),
    [doneRoot]: new Date(doneAtMs).toISOString(),
  });
  const tokens = reviewTokens(snap);

  // Capture the store's poll callback so we can deterministically trigger a mid-session poll failure.
  const realSetInterval = globalThis.setInterval;
  const realClearInterval = globalThis.clearInterval;
  const pollCallbacks = [];
  globalThis.setInterval = (fn) => {
    pollCallbacks.push(fn);
    return pollCallbacks.length;
  };
  globalThis.clearInterval = () => {};

  const screens = new Map();
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem() {
      return () => {};
    },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        stateCalls += 1;
        if (failState) {
          return Promise.reject(
            new Error(`Poll failed \u202e token=supersecret123 ${"detail ".repeat(40)}`),
          );
        }
        return Promise.resolve({
          checked: { [doneKey]: doneAtMs },
          watermarks: { [doneKey]: tokens[doneKey] },
          updatedAt: nowMs,
          orderUp: null,
        });
      }
      if (contract.name === "channels.catchup.check") {
        checkCalls += 1;
        return Promise.resolve({ key: readyKey, checkedAtMs: (nowSecs - 1800) * 1000, watermarkId: tokens[readyKey] });
      }
      if (contract.name === "channels.catchup.uncheck") {
        uncheckCalls += 1;
        return Promise.resolve({ key: doneKey });
      }
      if (contract.name === "thread.open") {
        openCalls += 1;
        if (deferredOpen) {
          const p = deferredOpen.promise;
          deferredOpen = null;
          return p;
        }
        return Promise.resolve({ agentId: "ag-ready-511" });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };

  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const stop = contributeCatchupBoard(client, () => snap, () => inboxLive, () => snapLinked);

  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: false, platform: "web" },
          navigation: { openAgent: (dest) => openedAgents.push(dest) },
          params: {},
        }),
      );
    });
    await act(async () => { await Promise.resolve(); });
    assert.equal(stateCalls, 1);
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-error-banner" }).length, 0);

    // Trigger mid-session poll failure AFTER initial success (`loaded === true`, `loadError !== null`).
    failState = true;
    assert.ok(pollCallbacks.length >= 1, "store should schedule background poll");
    await act(async () => {
      pollCallbacks[0]();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(stateCalls, 2);

    // Bounded safe loadError text rendered (bidi/secret scrubbed, <= 160 chars).
    const banner = tree.root.findByProps({ testID: "gk-catchup-error-banner" });
    const bannerText = textContent(banner);
    assert.doesNotMatch(bannerText, /supersecret123|\u202e/);
    assert.ok(bannerText.length <= 180, "loadError banner text stays bounded");

    // Both ✓ Checked and Reopen are disabled AND fire 0 RPCs when invoked.
    const checkBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Mark Ready item checked");
    const reopenBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Move Done item back to Ready to check");
    assert.equal(checkBtn?.props.disabled, true);
    assert.equal(reopenBtn?.props.disabled, true);
    await act(async () => {
      checkBtn.props.onPress();
      reopenBtn.props.onPress();
      await Promise.resolve();
    });
    assert.equal(checkCalls, 0);
    assert.equal(uncheckCalls, 0);

    // Open preserves navigation (`thread.open` + `openAgent`) while blocking auto-ack (`checkCalls === 0`).
    const openBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open thread for Ready item");
    assert.ok(openBtn);
    await act(async () => {
      openBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(openCalls, 1);
    assert.deepEqual(openedAgents, [{ agentId: "ag-ready-511" }]);
    assert.equal(checkCalls, 0, "Open auto-ack must be blocked during mid-session poll failure");

    // Direct store: delayed Open started while live, crossing poll failure -> Retry recovery,
    // still completes navigation but MUST NOT auto-ack after crossing an outage boundary!
    const directStore = createBoardClientStore(client);
    failState = false;
    await directStore.refresh();
    assert.equal(directStore.getSnapshot().loaded, true);
    let resolveDelayedOpen;
    deferredOpen = { promise: new Promise((res) => { resolveDelayedOpen = res; }) };
    const delayedOpenedAgents = [];
    const delayedOpenPromise = directStore.openThread(
      {
        key: readyKey,
        channel: opsChannel,
        root: readyRoot,
        activityMs: (nowSecs - 1800) * 1000,
        watermarkId: tokens[readyKey],
        canCheck: true,
        newResult: null,
        blocks: null,
      },
      { openAgent: (dest) => delayedOpenedAgents.push(dest) },
    );
    failState = true;
    await directStore.refresh();
    assert.notEqual(directStore.getSnapshot().loadError, null);
    await directStore.check({ key: readyKey, channel: opsChannel, root: readyRoot, activityMs: (nowSecs - 1800) * 1000, watermarkId: tokens[readyKey] });
    await directStore.uncheck({ key: doneKey, channel: opsChannel, root: doneRoot });
    assert.equal(checkCalls, 0, "direct store.check must be blocked while loadError !== null");
    assert.equal(uncheckCalls, 0, "direct store.uncheck must be blocked while loadError !== null");
    failState = false;
    await directStore.refresh();
    assert.equal(directStore.getSnapshot().loadError, null);
    resolveDelayedOpen({ agentId: "ag-delayed-511" });
    await delayedOpenPromise;
    assert.deepEqual(delayedOpenedAgents, [{ agentId: "ag-delayed-511" }], "delayed Open still preserves navigation");
    assert.equal(checkCalls, 0, "delayed Open crossing failure+Retry must not fire stale auto-ack");
    directStore.dispose();

    // Retry on Screen succeeds -> banner clears, ✓ Checked and Reopen re-enable and fire RPCs.
    failState = false;
    const retryBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Retry loading catch-up state");
    await act(async () => {
      retryBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-error-banner" }).length, 0);
    const checkBtnAfter = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Mark Ready item checked");
    const reopenBtnAfter = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Move Done item back to Ready to check");
    assert.equal(checkBtnAfter?.props.disabled, false);
    assert.equal(reopenBtnAfter?.props.disabled, false);
    await act(async () => {
      checkBtnAfter.props.onPress();
      reopenBtnAfter.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(checkCalls, 1);
    assert.equal(uncheckCalls, 1);
  } finally {
    globalThis.setInterval = realSetInterval;
    globalThis.clearInterval = realClearInterval;
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("Andon pulse uses neutral done count across live->failed->live, keeps desktop+phone Team activity/New result/no-Check controls, and enforces 2h mobile ready threshold", { timeout: 10_000 }, async () => {
  const resultRoot = hex(521);
  const teamRoot = hex(523);
  const readyRoot = hex(522);
  const otherStarter = hex(0xb);
  const summaryId = hex(0x5210);
  const resultAt = nowSecs - 600;
  let failOpenNav = true;

  let currentActivity = {
    status: "live",
    marker: { epoch: "ep-1", sequence: 4 },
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
        people: ["You", "Alice"],
        threads: [
          {
            root: resultRoot,
            messages: 2,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: resultAt,
            lastAuthor: hex(101),
            lastPreview: "Finished summary",
            rootPreview: "Ordinary completion task",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                summaryId,
                at: resultAt,
                text: "All done with summary.",
              },
            ],
            agentFacts: {
              complete: true,
              viewerOwnsAgent: true,
              allStopped: true,
              latest: {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                summaryId,
                at: resultAt,
                text: "All done with summary.",
              },
              viewerBlocked: null,
              active: null,
            },
          },
          {
            root: teamRoot,
            messages: 2,
            people: ["Alice"],
            starter: { pubkey: otherStarter, name: "Alice" },
            participants: [{ pubkey: otherStarter, name: "Alice" }],
            viewerMentioned: false,
            openable: true,
            lastAt: nowSecs - 300,
            lastAuthor: otherStarter,
            lastPreview: "Team progress update",
            rootPreview: "Collapsed team thread",
            agents: [],
            agentFacts: {
              complete: true,
              viewerOwnsAgent: false,
              allStopped: true,
              latest: null,
              viewerBlocked: null,
              active: null,
            },
          },
        ],
      },
    ],
  };
  let currentLinked = { linkedBindings: undefined, runOpeners: new Map(), runOpenError: null };

  const listeners = new Set();
  const pushActivity = (next, nextLinked = currentLinked) => {
    currentActivity = next;
    currentLinked = nextLinked;
    for (const l of listeners) l();
  };
  const useActivityFeed = () =>
    React.useSyncExternalStore(
      (l) => {
        listeners.add(l);
        return () => listeners.delete(l);
      },
      () => currentActivity,
    );

  const screens = new Map();
  let checkCalls = 0;
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem() {
      return () => {};
    },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({
          checked: {},
          watermarks: {},
          updatedAt: nowMs,
          orderUp: null,
        });
      }
      if (contract.name === "thread.open") {
        return Promise.resolve({ agentId: "ag-result-521" });
      }
      if (contract.name === "channels.catchup.check") {
        checkCalls += 1;
        return Promise.resolve({
          key: `s1:${viewer}:${opsChannel}:${resultRoot}`,
          checkedAtMs: resultAt * 1000,
          watermarkId: `result:summary:${summaryId}`,
        });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const stop = contributeCatchupBoard(client, useActivityFeed, () => inboxLive, () => currentLinked);

  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    const nav = {
      openAgent: () => {
        if (failOpenNav) return Promise.reject(new Error("Nav rejected"));
      },
    };
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: false, platform: "web" },
          navigation: nav,
          params: {},
        }),
      );
    });
    await act(async () => { await Promise.resolve(); });

    // 1. Live + loaded with 2 done_today (New result + collapsed Team activity) -> neutral "2 done today" (never "All checked"),
    //    no ✓ Checked button on ordinary completions, and Team activity stays collapsed.
    const desktopText = textContent(tree.toJSON());
    const livePulse = tree.root.findAllByProps({ testID: "gk-catchup-andon-pulse" });
    assert.equal(livePulse.length, 1);
    assert.equal(textContent(livePulse[0]), "2 done today");
    assert.doesNotMatch(desktopText, /All checked|✓ Checked|Collapsed team thread/);
    assert.match(desktopText, /New result/);
    const desktopTeamToggle = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Team activity, 1 thread");
    assert.equal(desktopTeamToggle?.props.accessibilityState?.expanded, false);

    // 2. Transition live -> failed with IDENTICAL cached done_today count -> suppresses neutral done count.
    await act(async () => {
      pushActivity({
        ...currentActivity,
        status: "stale",
        error: "Relay disconnected",
      });
    });
    assert.equal(
      tree.root.findAllByProps({ testID: "gk-catchup-andon-pulse" }).length,
      0,
      "done count pulse must be suppressed when activity feed transitions live -> failed",
    );

    // 3. Transition failed -> live -> neutral "2 done today" returns cleanly.
    await act(async () => {
      pushActivity({
        ...currentActivity,
        status: "live",
        error: null,
      });
    });
    const recoveredPulse = tree.root.findAllByProps({ testID: "gk-catchup-andon-pulse" });
    assert.equal(recoveredPulse.length, 1);
    assert.equal(textContent(recoveredPulse[0]), "2 done today");

    // 3b. Failed Open navigation on desktop preserves New result and fires 0 check RPCs.
    const openResultBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open thread for Ordinary completion task");
    assert.ok(openResultBtn);
    await act(async () => {
      openResultBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(checkCalls, 0);
    assert.match(textContent(tree.toJSON()), /New result/);

    // 4. Phone view keeps Team activity collapsed on Done tab, no Check controls on ordinary completions,
    //    and preserves New result on failed Open.
    await act(async () => {
      tree.update(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: true, platform: "web" },
          navigation: nav,
          params: {},
        }),
      );
    });
    const doneTab = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Done, 2");
    assert.ok(doneTab);
    await act(async () => { doneTab.props.onPress(); });
    const phoneDoneText = textContent(tree.toJSON());
    assert.doesNotMatch(phoneDoneText, /All checked|✓ Checked|Collapsed team thread/);
    assert.match(phoneDoneText, /New result/);
    const phoneTeamToggle = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Team activity, 1 thread");
    assert.equal(phoneTeamToggle?.props.accessibilityState?.expanded, false);
    const phoneOpenResultBtn = tree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open thread for Ordinary completion task");
    assert.ok(phoneOpenResultBtn);
    await act(async () => {
      phoneOpenResultBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(checkCalls, 0);
    assert.match(textContent(tree.toJSON()), /New result/);

    // 5. Mobile ready-only threshold is 2h (not 30m): 45m verified review stays calm; 3h verified review surfaces pulse.
    const makeReadyState = (waitSecs) => {
      const nextAct = {
        ...currentActivity,
        channels: [
          {
            ...currentActivity.channels[0],
            threads: [
              {
                root: readyRoot,
                messages: 2,
                people: ["You", "Forger"],
                starter: { pubkey: viewer, name: "You" },
                participants: [{ pubkey: viewer, name: "You" }],
                openable: true,
                lastAt: nowSecs - waitSecs,
                lastAuthor: hex(101),
                lastPreview: "Ready PR",
                rootPreview: "Ready mobile review",
                agents: [
                  {
                    pubkey: hex(101),
                    name: "Forger",
                    owner: { pubkey: viewer, name: "You" },
                    state: "stopped",
                    reason: "",
                    source: "summary",
                    at: nowSecs - waitSecs,
                    text: "Ready.",
                  },
                ],
              },
            ],
          },
        ],
      };
      return {
        nextAct,
        nextLinked: timedReviewFixture(nextAct, {
          [readyRoot]: new Date(nowMs - waitSecs * 1000).toISOString(),
        }),
      };
    };

    const ready45 = makeReadyState(45 * 60);
    await act(async () => {
      pushActivity(ready45.nextAct, ready45.nextLinked);
    });
    assert.equal(
      tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" }).length,
      0,
      "45m ready-only item must stay calm below 2h mobile threshold",
    );

    const ready3h = makeReadyState(3 * 3600);
    await act(async () => {
      pushActivity(ready3h.nextAct, ready3h.nextLinked);
    });
    const mobilePulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(mobilePulse.length, 1);
    assert.match(textContent(mobilePulse[0]), /oldest waiting 3h/);
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("delayed same-key queued mutations skip dispatch during outage in both directions without losing in-flight reconciliation", { timeout: 10_000 }, async () => {
  const defer = () => {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  };

  const rootA = hex(531);
  const keyA = scopedThreadCheckKey(viewer, opsChannel, rootA);
  const actMs = (nowSecs - 900) * 1000;
  const reviewWm = `review:${"a".repeat(32)}`;
  const cardA = { key: keyA, channel: opsChannel, root: rootA, activityMs: actMs, watermarkId: reviewWm };

  let failState = false;
  let serverChecked = {};
  let serverWatermarks = {};
  let checkRpcCount = 0;
  let uncheckRpcCount = 0;
  let pendingCheck = null;
  let pendingUncheck = null;

  const client = {
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        if (failState) return Promise.reject(new Error("Outage during queued mutation"));
        return Promise.resolve({
          checked: { ...serverChecked },
          watermarks: { ...serverWatermarks },
          updatedAt: nowMs,
          orderUp: null,
        });
      }
      if (contract.name === "channels.catchup.check") {
        checkRpcCount += 1;
        if (pendingCheck) {
          const d = pendingCheck;
          pendingCheck = null;
          return d.promise;
        }
        serverChecked = { ...serverChecked, [keyA]: actMs };
        serverWatermarks = { ...serverWatermarks, [keyA]: reviewWm };
        return Promise.resolve({ key: keyA, checkedAtMs: actMs, watermarkId: reviewWm });
      }
      if (contract.name === "channels.catchup.uncheck") {
        uncheckRpcCount += 1;
        if (pendingUncheck) {
          const d = pendingUncheck;
          pendingUncheck = null;
          return d.promise;
        }
        const nextChecked = { ...serverChecked };
        const nextWatermarks = { ...serverWatermarks };
        delete nextChecked[keyA];
        delete nextWatermarks[keyA];
        serverChecked = nextChecked;
        serverWatermarks = nextWatermarks;
        return Promise.resolve({ key: keyA });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };

  const store = createBoardClientStore(client);
  try {
    // Direction 1: Check A in flight -> queue Reopen A -> refresh fails -> Check A completes.
    await store.refresh();
    assert.equal(store.getSnapshot().loaded, true);

    const check1 = defer();
    pendingCheck = check1;
    const checkPromise1 = store.check(cardA);
    assert.equal(checkRpcCount, 1);
    const uncheckPromise1 = store.uncheck(cardA);
    assert.equal(uncheckRpcCount, 0, "queued Reopen waits behind in-flight Check");
    assert.equal(store.getSnapshot().effective?.checked[keyA], undefined, "optimistic Reopen active before outage");

    failState = true;
    await store.refresh();
    assert.notEqual(store.getSnapshot().loadError, null);

    // Complete in-flight Check A -> confirmed retains Check A, queued Reopen A is skipped with 0 delayed writes.
    serverChecked = { [keyA]: actMs };
    serverWatermarks = { [keyA]: reviewWm };
    check1.resolve({ key: keyA, checkedAtMs: actMs, watermarkId: reviewWm });
    await Promise.all([checkPromise1, uncheckPromise1]);

    assert.equal(uncheckRpcCount, 0, "queued Reopen must NOT dispatch during outage");
    assert.equal(store.getSnapshot().confirmed?.checked[keyA], actMs, "in-flight Check reconciliation preserved");
    assert.equal(store.getSnapshot().confirmed?.watermarks[keyA], reviewWm, "in-flight review watermark preserved");
    assert.equal(store.getSnapshot().effective?.checked[keyA], actMs, "skipped Reopen optimistic state discarded");
    assert.equal(store.getSnapshot().busyKeys.size, 0, "busy count cleared cleanly");

    // Retry recovers -> Reopen now works cleanly.
    failState = false;
    await store.refresh();
    assert.equal(store.getSnapshot().loadError, null);

    // Direction 2: Reopen A in flight -> queue Check A -> refresh fails -> Reopen A completes.
    const uncheck2 = defer();
    pendingUncheck = uncheck2;
    const uncheckPromise2 = store.uncheck(cardA);
    assert.equal(uncheckRpcCount, 1);
    const checkPromise2 = store.check(cardA);
    assert.equal(checkRpcCount, 1, "queued Check waits behind in-flight Reopen");
    assert.equal(store.getSnapshot().effective?.checked[keyA], actMs, "optimistic Check active before outage");

    failState = true;
    await store.refresh();
    assert.notEqual(store.getSnapshot().loadError, null);

    // Complete in-flight Reopen A -> confirmed removes A, queued Check A is skipped with 0 delayed writes.
    serverChecked = {};
    serverWatermarks = {};
    uncheck2.resolve({ key: keyA });
    await Promise.all([uncheckPromise2, checkPromise2]);

    assert.equal(checkRpcCount, 1, "queued Check must NOT dispatch during outage");
    assert.equal(store.getSnapshot().confirmed?.checked[keyA], undefined, "in-flight Reopen reconciliation preserved");
    assert.equal(store.getSnapshot().effective?.checked[keyA], undefined, "skipped Check optimistic state discarded");
    assert.equal(store.getSnapshot().busyKeys.size, 0, "busy count cleared cleanly");

    // Retry recovers -> Check now works cleanly.
    failState = false;
    await store.refresh();
    assert.equal(store.getSnapshot().loadError, null);
    await store.check(cardA);
    assert.equal(checkRpcCount, 2);
    assert.equal(store.getSnapshot().confirmed?.checked[keyA], actMs);
    assert.equal(store.getSnapshot().busyKeys.size, 0);
  } finally {
    store.dispose();
  }
});

test("projectVerifiedBoardLinks masks non-viewer waiting run without stall or step/outcome/blocker/question leakage while keeping viewer controls", { timeout: 10_000 }, async () => {
  const otherOwner = hex(0xb);
  const runMaskedId = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
  const runViewerId = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
  const handoffMasked = hex(701);
  const rootMasked = hex(702);
  const handoffViewer = hex(703);
  const rootViewer = hex(704);
  const parentMasked = "parent-702";
  const parentViewer = "parent-704";
  const updatedIso = new Date(nowMs - 45 * 60_000).toISOString();

  const SENTINEL_STEP = "PrivateStepToken991";
  const SENTINEL_OUTCOME = "PrivateOutcomeToken992";
  const SENTINEL_BLOCKER = "PrivateBlockerToken993";
  const SENTINEL_QUESTION = "PrivateQuestionToken994";
  for (const s of [SENTINEL_STEP, SENTINEL_OUTCOME, SENTINEL_BLOCKER, SENTINEL_QUESTION]) {
    assert.equal(cleanReceiptText(s), s, "sentinel must survive cleanReceiptText unchanged");
  }

  const activity = {
    status: "live",
    marker: { epoch: "ep-mask", sequence: 1 },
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
        people: ["You", "Other"],
        threads: [
          {
            root: rootMasked,
            messages: 2,
            people: ["You", "Other"],
            starter: { pubkey: otherOwner, name: "Other" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            startedAt: nowSecs - 60 * 60,
            lastAt: nowSecs - 45 * 60,
            lastAuthor: otherOwner,
            lastPreview: "Kickoff thread",
            rootPreview: "Shared workspace run",
            agents: [],
          },
          {
            root: rootViewer,
            messages: 2,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            startedAt: nowSecs - 50 * 60,
            lastAt: nowSecs - 15 * 60,
            lastAuthor: viewer,
            lastPreview: "My deploy request",
            rootPreview: "Viewer deploy run",
            agents: [],
          },
        ],
      },
    ],
  };

  const maskedRead = {
    viewer,
    parentId: parentMasked,
    epoch: "ep-mask",
    channel: opsChannel,
    root: rootMasked,
    generation: 1,
    bindings: [
      {
        childId: "child-702",
        handoffId: handoffMasked,
        runId: runMaskedId,
        revision: 2,
        attempt: 1,
        review: { state: "open", merged: false, assignee: otherOwner, action: "review", head: "a".repeat(40), requestId: "req-mask" },
      },
    ],
    snapshots: [
      {
        version: 1,
        handoffId: handoffMasked,
        channel: opsChannel,
        root: rootMasked,
        runId: runMaskedId,
        revision: 2,
        state: "waiting",
        goal: "Deploy billing change",
        step: SENTINEL_STEP,
        updatedAt: updatedIso,
        blocker: SENTINEL_BLOCKER,
        outcome: SENTINEL_OUTCOME,
        allowedActions: ["status"],
        runLink: null,
        decision: { id: "dec-1", assignee: otherOwner, question: SENTINEL_QUESTION },
      },
    ],
  };

  const viewerRead = {
    viewer,
    parentId: parentViewer,
    epoch: "ep-mask",
    channel: opsChannel,
    root: rootViewer,
    generation: 1,
    bindings: [
      {
        childId: "child-704",
        handoffId: handoffViewer,
        runId: runViewerId,
        revision: 2,
        attempt: 1,
        decisionId: "dec-mine",
      },
    ],
    snapshots: [
      {
        version: 1,
        handoffId: handoffViewer,
        channel: opsChannel,
        root: rootViewer,
        runId: runViewerId,
        revision: 2,
        state: "waiting",
        goal: "Ship viewer release",
        step: "Viewer review step",
        updatedAt: new Date(nowMs - 15 * 60_000).toISOString(),
        blocker: "Approve viewer deploy?",
        outcome: null,
        allowedActions: ["status"],
        runLink: null,
        decision: { id: "dec-mine", assignee: viewer, question: "Approve viewer deploy?" },
      },
    ],
  };

  const projected = projectVerifiedBoardLinks({
    activity,
    reads: [
      { parentId: parentMasked, channel: opsChannel, root: rootMasked, generation: 1, read: maskedRead },
      { parentId: parentViewer, channel: opsChannel, root: rootViewer, generation: 1, read: viewerRead },
    ],
    nowSecs,
    getActivity: () => activity,
    isStillMounted: () => true,
    currentGeneration: () => 1,
    readLatestAuthForTarget: () => null,
  });

  assert.equal(projected.linkedBindings.length, 2);
  const maskedBinding = projected.linkedBindings.find((b) => b.root === rootMasked);
  const viewerBinding = projected.linkedBindings.find((b) => b.root === rootViewer);
  assert.equal(maskedBinding?.state, "running");
  assert.equal(maskedBinding?.maskedWait, true);
  assert.equal(maskedBinding?.step, null);
  assert.equal(maskedBinding?.outcome, null);
  assert.equal(maskedBinding?.blocker, null);
  assert.equal(maskedBinding?.review, null);

  assert.equal(viewerBinding?.state, "waiting");
  assert.equal(viewerBinding?.maskedWait, undefined);
  assert.equal(viewerBinding?.step, "Viewer review step");
  assert.equal(viewerBinding?.blocker, "Approve viewer deploy?");

  const model = buildGhostKitchenCatchupBoard({
    activity,
    inbox: { status: "live", items: [] },
    linkedBindings: projected.linkedBindings,
    nowMs,
  });
  const maskedCard = model.byBucket.in_progress.find((c) => c.root === rootMasked);
  assert.ok(maskedCard);
  assert.equal(maskedCard.hasWorkEvidence, false);
  const maskedTiming = deriveCardTiming(maskedCard, nowMs);
  assert.equal(maskedTiming.isStalled, false);
  assert.equal(maskedTiming.activeMs, null);
  assert.equal(maskedTiming.label, "45m ago");
  assert.equal(model.stalledActiveCount, 0);

  const viewerCard = model.byBucket.needs_you.find((c) => c.root === rootViewer);
  assert.ok(viewerCard, "legitimate viewer decision remains in needs_you");

  // Render full CatchupBoardScreen with projected linkedBindings and verify zero sentinel leak + preserved viewer controls.
  const screens = new Map();
  const client = {
    addScreen(entry) {
      screens.set(entry.id, entry);
      return () => screens.delete(entry.id);
    },
    addSidebarHeaderItem() {
      return () => {};
    },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const stop = contributeCatchupBoard(
    client,
    () => activity,
    () => inboxLive,
    () => projected,
  );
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

    const renderedText = textContent(tree.toJSON());
    const serialized = JSON.stringify({ maskedBinding, maskedCard, maskedTiming, renderedText });
    for (const sentinel of [SENTINEL_STEP, SENTINEL_OUTCOME, SENTINEL_BLOCKER, SENTINEL_QUESTION]) {
      assert.doesNotMatch(serialized, new RegExp(sentinel), `must not leak ${sentinel}`);
    }
    assert.match(renderedText, /Viewer review step/, "legitimate viewer step remains rendered");
    assert.match(renderedText, /Approve viewer deploy\?/, "legitimate viewer decision prompt remains rendered");
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("queued Check/Reopen across failure+Retry before predecessor settles, superseded Retry follow-up refresh, and delayed Open on canCheck:false New result with zero s1: writes", { timeout: 10_000 }, async () => {
  const defer = () => {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  };

  const rootA = hex(0x541);
  const keyA = scopedThreadCheckKey(viewer, opsChannel, rootA);
  const rootResult = hex(0x542);
  const resultKeyV1 = scopedThreadCheckKey(viewer, opsChannel, rootResult);
  const resultKeyS1 = resultKeyV1.replace(/^v1:/, "s1:");
  const actMs = (nowSecs - 900) * 1000;
  const reviewWm = `review:${"b".repeat(32)}`;
  const resultWm = `result:summary:${hex(0x5420)}`;
  const cardA = { key: keyA, channel: opsChannel, root: rootA, activityMs: actMs, watermarkId: reviewWm };
  const resultCard = {
    key: resultKeyV1,
    channel: opsChannel,
    root: rootResult,
    activityMs: actMs,
    watermarkId: null,
    canCheck: false,
    newResult: { activityMs: actMs, watermarkId: resultWm },
    blocks: null,
  };

  let failState = false;
  let stateCalls = 0;
  let checkRpcCount = 0;
  let uncheckRpcCount = 0;
  const s1CheckCalls = [];
  let serverChecked = {};
  let serverWatermarks = {};
  let pendingState = null;
  let pendingCheck = null;
  let pendingUncheck = null;
  let pendingOpen = null;

  const client = {
    rpc(contract, input) {
      if (contract.name === "channels.catchup.state") {
        stateCalls += 1;
        if (pendingState) {
          const d = pendingState;
          pendingState = null;
          return d.promise;
        }
        if (failState) return Promise.reject(new Error("State unavailable"));
        return Promise.resolve({
          checked: { ...serverChecked },
          watermarks: { ...serverWatermarks },
          updatedAt: nowMs,
          orderUp: null,
        });
      }
      if (contract.name === "channels.catchup.check") {
        checkRpcCount += 1;
        if (input?.root === rootResult) {
          s1CheckCalls.push(input);
          serverChecked = { ...serverChecked, [resultKeyS1]: actMs };
          serverWatermarks = { ...serverWatermarks, [resultKeyS1]: resultWm };
          return Promise.resolve({ key: resultKeyS1, checkedAtMs: actMs, watermarkId: resultWm });
        }
        if (pendingCheck) {
          const d = pendingCheck;
          pendingCheck = null;
          return d.promise;
        }
        serverChecked = { ...serverChecked, [keyA]: actMs };
        serverWatermarks = { ...serverWatermarks, [keyA]: reviewWm };
        return Promise.resolve({ key: keyA, checkedAtMs: actMs, watermarkId: reviewWm });
      }
      if (contract.name === "channels.catchup.uncheck") {
        uncheckRpcCount += 1;
        if (pendingUncheck) {
          const d = pendingUncheck;
          pendingUncheck = null;
          return d.promise;
        }
        const nextChecked = { ...serverChecked };
        const nextWatermarks = { ...serverWatermarks };
        delete nextChecked[keyA];
        delete nextWatermarks[keyA];
        serverChecked = nextChecked;
        serverWatermarks = nextWatermarks;
        return Promise.resolve({ key: keyA });
      }
      if (contract.name === "thread.open") {
        if (pendingOpen) {
          const d = pendingOpen;
          pendingOpen = null;
          return d.promise;
        }
        return Promise.resolve({ agentId: `ag-${input.root.slice(-4)}` });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };

  const store = createBoardClientStore(client);
  try {
    await store.refresh();
    assert.equal(store.getSnapshot().loaded, true);

    // 1. Direction 1 with Retry recovery BEFORE predecessor Check finishes:
    //    Check A in flight -> queue Reopen A -> poll fails -> Retry succeeds (loadError === null) ->
    //    Check A settles -> queued Reopen A MUST skip dispatch via outageGen mismatch!
    const check1 = defer();
    pendingCheck = check1;
    const checkPromise1 = store.check(cardA);
    assert.equal(checkRpcCount, 1);
    const uncheckPromise1 = store.uncheck(cardA);
    assert.equal(uncheckRpcCount, 0);

    failState = true;
    await store.refresh();
    assert.notEqual(store.getSnapshot().loadError, null);
    failState = false;
    await store.refresh();
    assert.equal(store.getSnapshot().loadError, null, "Retry recovered while predecessor Check still in flight");

    serverChecked = { [keyA]: actMs };
    serverWatermarks = { [keyA]: reviewWm };
    check1.resolve({ key: keyA, checkedAtMs: actMs, watermarkId: reviewWm });
    await Promise.all([checkPromise1, uncheckPromise1]);

    assert.equal(uncheckRpcCount, 0, "queued Reopen crossing failure+Retry must not dispatch");
    assert.equal(store.getSnapshot().confirmed?.checked[keyA], actMs);
    assert.equal(store.getSnapshot().effective?.checked[keyA], actMs, "skipped Reopen optimistic state discarded");
    assert.equal(store.getSnapshot().busyKeys.size, 0, "busy count released cleanly");

    // 2. Direction 2 with Retry recovery BEFORE predecessor Reopen finishes:
    //    Reopen A in flight -> queue Check A -> poll fails -> Retry succeeds (loadError === null) ->
    //    Reopen A settles -> queued Check A MUST skip dispatch via outageGen mismatch!
    const uncheck2 = defer();
    pendingUncheck = uncheck2;
    const uncheckPromise2 = store.uncheck(cardA);
    assert.equal(uncheckRpcCount, 1);
    const checkPromise2 = store.check(cardA);
    assert.equal(checkRpcCount, 1);

    failState = true;
    await store.refresh();
    assert.notEqual(store.getSnapshot().loadError, null);
    failState = false;
    await store.refresh();
    assert.equal(store.getSnapshot().loadError, null, "Retry recovered while predecessor Reopen still in flight");

    serverChecked = {};
    serverWatermarks = {};
    uncheck2.resolve({ key: keyA });
    await Promise.all([uncheckPromise2, checkPromise2]);

    assert.equal(checkRpcCount, 1, "queued Check crossing failure+Retry must not dispatch");
    assert.equal(store.getSnapshot().confirmed?.checked[keyA], undefined);
    assert.equal(store.getSnapshot().effective?.checked[keyA], undefined, "skipped Check optimistic state discarded");
    assert.equal(store.getSnapshot().busyKeys.size, 0, "busy count released cleanly");

    // 3. Superseded Retry while mutationGen changes forces a follow-up refresh that clears loadError.
    const check3 = defer();
    pendingCheck = check3;
    const checkPromise3 = store.check(cardA);
    assert.equal(checkRpcCount, 2);

    failState = true;
    await store.refresh();
    assert.notEqual(store.getSnapshot().loadError, null);

    failState = false;
    const retry1 = defer();
    pendingState = retry1;
    const stateCallsBeforeRetry = stateCalls;
    const retry1Promise = store.refresh();
    assert.equal(stateCalls, stateCallsBeforeRetry + 1);

    // Predecessor Check finishes while retry1 is in flight -> bumps mutationGen, superseding retry1.
    serverChecked = { [keyA]: actMs };
    serverWatermarks = { [keyA]: reviewWm };
    check3.resolve({ key: keyA, checkedAtMs: actMs, watermarkId: reviewWm });
    await checkPromise3;

    const retry2 = defer();
    pendingState = retry2;
    retry1.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs - 1000, orderUp: null });
    await retry1Promise;

    assert.equal(
      stateCalls,
      stateCallsBeforeRetry + 2,
      "superseded Retry while loadError !== null must force an immediate follow-up refresh",
    );
    assert.notEqual(store.getSnapshot().loadError, null, "loadError remains set until follow-up refresh succeeds");

    retry2.resolve({
      checked: { [keyA]: actMs },
      watermarks: { [keyA]: reviewWm },
      updatedAt: nowMs,
      orderUp: null,
    });
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(store.getSnapshot().loadError, null, "follow-up refresh clears loadError");
    assert.equal(store.getSnapshot().confirmed?.checked[keyA], actMs);

    // 4. Delayed Open on `canCheck: false` New result card during outage and across Retry:
    //    navigation succeeds in both cases with ZERO `s1:` writes; fresh post-Retry Open writes `s1:` cleanly.
    const openedAgents = [];
    const nav = { openAgent: (dest) => openedAgents.push(dest.agentId) };

    // 4a. Open started during outage -> navigation succeeds, zero s1: writes.
    failState = true;
    await store.refresh();
    assert.notEqual(store.getSnapshot().loadError, null);
    await store.openThread(resultCard, nav);
    assert.deepEqual(openedAgents, ["ag-0542"]);
    assert.equal(s1CheckCalls.length, 0, "Open during outage must issue zero s1: writes");
    assert.equal(store.getSnapshot().confirmed?.checked[resultKeyS1], undefined);
    assert.equal(store.getSnapshot().effective?.checked[resultKeyS1], undefined);

    // 4b. Delayed Open started while live, crossing poll failure -> Retry recovery before thread.open resolves ->
    //     navigation succeeds, zero s1: writes!
    failState = false;
    await store.refresh();
    assert.equal(store.getSnapshot().loadError, null);
    const delayedResultOpen = defer();
    pendingOpen = delayedResultOpen;
    const delayedResultPromise = store.openThread(resultCard, nav);

    failState = true;
    await store.refresh();
    assert.notEqual(store.getSnapshot().loadError, null);
    failState = false;
    await store.refresh();
    assert.equal(store.getSnapshot().loadError, null);

    delayedResultOpen.resolve({ agentId: "ag-0542-delayed" });
    await delayedResultPromise;
    assert.deepEqual(openedAgents, ["ag-0542", "ag-0542-delayed"]);
    assert.equal(s1CheckCalls.length, 0, "delayed Open on New result crossing failure+Retry must issue zero s1: writes");
    assert.equal(store.getSnapshot().confirmed?.checked[resultKeyS1], undefined);
    assert.equal(store.getSnapshot().effective?.checked[resultKeyS1], undefined);

    // 4c. Positive control: fresh Open after Retry recovery acknowledges `s1:` seen-result slot once.
    await store.openThread(resultCard, nav);
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(s1CheckCalls.length, 1);
    assert.equal(s1CheckCalls[0].watermarkId, resultWm);
    assert.equal(store.getSnapshot().confirmed?.checked[resultKeyS1], actMs);
    assert.equal(store.getSnapshot().confirmed?.watermarks[resultKeyS1], resultWm);
  } finally {
    store.dispose();
  }
});

test("successful current refresh clears older transient Open/Check errors restoring neutral done pulse and verified empty while older in-flight read preserves newer action error", { timeout: 10_000 }, async () => {
  const defer = () => {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  };

  // 1. Store-level race: an older in-flight refresh started BEFORE an action error must NOT erase it;
  //    a subsequent fresh healthy refresh DOES clear it.
  let pendingPoll = null;
  const raceStore = createBoardClientStore({
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        if (pendingPoll) {
          const d = pendingPoll;
          pendingPoll = null;
          return d.promise;
        }
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      if (contract.name === "thread.open") {
        return Promise.resolve({ agentId: "ag-race" });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  });
  try {
    await raceStore.refresh();
    const olderPoll = defer();
    pendingPoll = olderPoll;
    const olderPollPromise = raceStore.refresh();

    // Newer action error happens while `olderPoll` is still in flight.
    await raceStore.openThread(
      {
        key: scopedThreadCheckKey(viewer, opsChannel, hex(551)),
        channel: opsChannel,
        root: hex(551),
        activityMs: (nowSecs - 60) * 1000,
        watermarkId: null,
        canCheck: false,
        newResult: null,
        blocks: null,
      },
      { openAgent: () => Promise.reject(new Error("Nav failed during poll")) },
    );
    assert.equal(raceStore.getSnapshot().error, "Nav failed during poll");

    // Older in-flight poll completes -> updates state but MUST NOT erase the newer action error.
    olderPoll.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
    await olderPollPromise;
    assert.equal(
      raceStore.getSnapshot().error,
      "Nav failed during poll",
      "older in-flight refresh must not erase a newer action error",
    );

    // A fresh healthy refresh started AFTER the action error clears it cleanly.
    await raceStore.refresh();
    assert.equal(raceStore.getSnapshot().error, null, "newer healthy refresh clears older transient action error");
  } finally {
    raceStore.dispose();
  }

  // Capture store background poll callbacks to trigger healthy refreshes deterministically on Screen.
  const realSetInterval = globalThis.setInterval;
  const realClearInterval = globalThis.clearInterval;
  const pollCallbacks = [];
  globalThis.setInterval = (fn) => {
    pollCallbacks.push(fn);
    return pollCallbacks.length;
  };
  globalThis.clearInterval = () => {};

  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  let doneTree = null;
  let emptyTree = null;
  let stopDone = null;
  let stopEmpty = null;
  try {
    // 2. Failed Open suppresses neutral done pulse while preserving New result;
    //    subsequent healthy refresh clears state.error and restores neutral "1 done today" pulse.
    const resultRoot = hex(552);
    const resultSummaryId = hex(0x5520);
    const doneActivity = {
      status: "live",
      marker: { epoch: "ep-err-done", sequence: 1 },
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
          people: ["You", "Forger"],
          threads: [
            {
              root: resultRoot,
              messages: 2,
              people: ["You", "Forger"],
              starter: { pubkey: viewer, name: "You" },
              participants: [{ pubkey: viewer, name: "You" }],
              openable: true,
              lastAt: nowSecs - 300,
              lastAuthor: hex(101),
              lastPreview: "Summary posted",
              rootPreview: "Completed summary task",
              agents: [
                {
                  pubkey: hex(101),
                  name: "Forger",
                  owner: { pubkey: viewer, name: "You" },
                  state: "stopped",
                  reason: "",
                  source: "summary",
                  summaryId: resultSummaryId,
                  at: nowSecs - 300,
                  text: "Summary posted.",
                },
              ],
              agentFacts: {
                complete: true,
                viewerOwnsAgent: true,
                allStopped: true,
                latest: {
                  pubkey: hex(101),
                  name: "Forger",
                  owner: { pubkey: viewer, name: "You" },
                  state: "stopped",
                  reason: "",
                  source: "summary",
                  summaryId: resultSummaryId,
                  at: nowSecs - 300,
                  text: "Summary posted.",
                },
                viewerBlocked: null,
                active: null,
              },
            },
          ],
        },
      ],
    };

    const doneScreens = new Map();
    const doneClient = {
      addScreen(entry) { doneScreens.set(entry.id, entry); return () => doneScreens.delete(entry.id); },
      addSidebarHeaderItem() { return () => {}; },
      rpc(contract) {
        if (contract.name === "channels.catchup.state") {
          return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
        }
        if (contract.name === "thread.open") {
          return Promise.resolve({ agentId: "ag-552" });
        }
        throw new Error(`Unexpected RPC ${contract.name}`);
      },
    };
    stopDone = contributeCatchupBoard(
      doneClient,
      () => doneActivity,
      () => inboxLive,
      () => ({ linkedBindings: undefined, runOpeners: new Map(), runOpenError: null }),
    );
    const DoneScreen = doneScreens.get(BOARD_SCREEN).Component;
    await act(async () => {
      doneTree = create(
        React.createElement(DoneScreen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: false, platform: "web" },
          navigation: { openAgent: () => Promise.reject(new Error("Open failed transiently")) },
          params: {},
        }),
      );
    });
    await act(async () => { await Promise.resolve(); });
    assert.equal(textContent(doneTree.root.findByProps({ testID: "gk-catchup-andon-pulse" })), "1 done today");

    const openBtn = doneTree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Open thread for Completed summary task");
    await act(async () => {
      openBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.match(textContent(doneTree.toJSON()), /Open failed transiently/);
    assert.match(textContent(doneTree.toJSON()), /New result/);
    assert.equal(
      doneTree.root.findAllByProps({ testID: "gk-catchup-andon-pulse" }).length,
      0,
      "transient Open error suppresses done pulse until a healthy refresh clears it",
    );

    assert.ok(pollCallbacks.length >= 1);
    await act(async () => {
      pollCallbacks[0]();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.doesNotMatch(textContent(doneTree.toJSON()), /Open failed transiently/);
    assert.equal(
      textContent(doneTree.root.findByProps({ testID: "gk-catchup-andon-pulse" })),
      "1 done today",
      "healthy refresh clears transient Open error and restores neutral done pulse",
    );

    // 3. Failed Check followed by empty live feed blocks "All caught up";
    //    subsequent healthy refresh clears state.error and restores verified empty "✓ All caught up".
    const checkRoot = hex(553);
    let emptyActivity = {
      status: "live",
      marker: { epoch: "ep-err-empty", sequence: 1 },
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
          people: ["You", "Forger"],
          threads: [
            {
              root: checkRoot,
              messages: 2,
              people: ["You", "Forger"],
              starter: { pubkey: viewer, name: "You" },
              participants: [{ pubkey: viewer, name: "You" }],
              openable: true,
              lastAt: nowSecs - 600,
              lastAuthor: hex(101),
              lastPreview: "PR ready",
              rootPreview: "PR check failure task",
              agents: [
                {
                  pubkey: hex(101),
                  name: "Forger",
                  owner: { pubkey: viewer, name: "You" },
                  state: "stopped",
                  reason: "",
                  source: "summary",
                  at: nowSecs - 600,
                  text: "PR ready.",
                },
              ],
            },
          ],
        },
      ],
    };
    const emptyListeners = new Set();
    const useEmptyActivity = () =>
      React.useSyncExternalStore(
        (l) => { emptyListeners.add(l); return () => emptyListeners.delete(l); },
        () => emptyActivity,
      );
    const pushEmptyActivity = (next) => {
      emptyActivity = next;
      for (const l of emptyListeners) l();
    };
    const emptyScreens = new Map();
    const emptyClient = {
      addScreen(entry) { emptyScreens.set(entry.id, entry); return () => emptyScreens.delete(entry.id); },
      addSidebarHeaderItem() { return () => {}; },
      rpc(contract) {
        if (contract.name === "channels.catchup.state") {
          return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
        }
        if (contract.name === "channels.catchup.check") {
          return Promise.reject(new Error("Check write rejected"));
        }
        throw new Error(`Unexpected RPC ${contract.name}`);
      },
    };
    stopEmpty = contributeCatchupBoard(
      emptyClient,
      useEmptyActivity,
      () => inboxLive,
      () => reviewFixture(emptyActivity),
    );
    const EmptyScreen = emptyScreens.get(BOARD_SCREEN).Component;
    await act(async () => {
      emptyTree = create(
        React.createElement(EmptyScreen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: false, platform: "web" },
          navigation: { openAgent: () => {} },
          params: {},
        }),
      );
    });
    await act(async () => { await Promise.resolve(); });

    const checkBtn = emptyTree.root
      .findAllByType("Pressable")
      .find((p) => p.props.accessibilityLabel === "Mark PR check failure task checked");
    assert.ok(checkBtn);
    await act(async () => {
      checkBtn.props.onPress();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.match(textContent(emptyTree.toJSON()), /Check write rejected/);

    // Feed becomes empty while transient check error is active -> MUST NOT show "All caught up".
    await act(async () => {
      pushEmptyActivity({
        ...emptyActivity,
        channels: [{ ...emptyActivity.channels[0], threads: [] }],
      });
    });
    const blockedEmptyText = textContent(emptyTree.toJSON());
    assert.doesNotMatch(blockedEmptyText, /All caught up/);
    assert.match(blockedEmptyText, /Could not verify channel activity/);

    // Newer healthy refresh clears the transient Check error and restores verified empty "✓ All caught up".
    assert.ok(pollCallbacks.length >= 2);
    await act(async () => {
      pollCallbacks[1]();
      await Promise.resolve();
      await Promise.resolve();
    });
    const restoredEmptyText = textContent(emptyTree.toJSON());
    assert.doesNotMatch(restoredEmptyText, /Check write rejected/);
    assert.match(restoredEmptyText, /✓ All caught up/);
  } finally {
    globalThis.setInterval = realSetInterval;
    globalThis.clearInterval = realClearInterval;
    if (doneTree) await act(async () => { doneTree.unmount(); });
    if (emptyTree) await act(async () => { emptyTree.unmount(); });
    stopDone?.();
    stopEmpty?.();
  }
});

test("in_progress Andon pulse uses neutral count across waiting-only, masked-wait, pending-only, and mixed actual-worker cases", { timeout: 10_000 }, async () => {
  const viewer = hex(7);
  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const opsChannel = "d1d2d3d4-1111-4111-8111-111111111111";
  const epoch = "d2d2d3d4-2222-4222-8222-222222222222";
  const nowMs = PINNED_NOW_MS;
  const nowSecs = PINNED_NOW_SECS;
  const rootWaiting = hex(901);
  const rootMasked = hex(902);
  const rootPending = hex(903);
  const rootWorking = hex(904);
  const runMasked = "99020000-0000-4000-8000-000000000002";
  const runPending = "99030000-0000-4000-8000-000000000003";

  const makeAct = (threads) => ({
    status: "live",
    marker: { epoch, sequence: 1 },
    refreshedAt: nowMs,
    error: null,
    viewer,
    channels: [{ channel: opsChannel, name: "ops", canPost: true, threads }],
  });

  const waitingThread = {
    root: rootWaiting,
    openable: true,
    workspaceKnown: true,
    startedAt: nowSecs - 600,
    lastAt: nowSecs - 300,
    rootPreview: "Waiting-only agent thread",
    lastPreview: "Waiting for upstream CI",
    agents: [
      {
        pubkey: hex(0x901),
        name: "Watcher",
        owner: { pubkey: viewer, name: "You" },
        state: "waiting",
        reason: "CI",
        source: "summary",
        at: nowSecs - 300,
        text: "Waiting on external webhook",
      },
    ],
  };
  const maskedThread = {
    root: rootMasked,
    openable: true,
    workspaceKnown: true,
    startedAt: nowSecs - 3000,
    lastAt: nowSecs - 2400,
    rootPreview: "Masked non-viewer wait thread",
    lastPreview: "Running",
    agents: [],
  };
  const pendingThread = {
    root: rootPending,
    openable: true,
    workspaceKnown: true,
    startedAt: nowSecs - 1800,
    lastAt: nowSecs - 1200,
    rootPreview: "Pending-only linked run thread",
    lastPreview: "Queued",
    agents: [],
  };
  const workingThread = {
    root: rootWorking,
    openable: true,
    workspaceKnown: true,
    startedAt: nowSecs - 300,
    lastAt: nowSecs - 60,
    rootPreview: "Actual active worker thread",
    lastPreview: "Compiling",
    agents: [
      {
        pubkey: hex(0x904),
        name: "Builder",
        owner: { pubkey: viewer, name: "You" },
        state: "working",
        reason: "",
        source: "summary",
        at: nowSecs - 60,
        text: "Running build",
      },
    ],
  };

  const maskedBinding = {
    viewer,
    epoch,
    channel: opsChannel,
    root: rootMasked,
    runId: runMasked,
    state: "running",
    maskedWait: true,
    step: "PrivatePulseStep901",
    outcome: "PrivatePulseOutcome902",
    blocker: "PrivatePulseBlocker903",
    updatedAt: new Date(nowMs - 40 * 60_000).toISOString(),
  };
  const pendingBinding = {
    viewer,
    epoch,
    channel: opsChannel,
    root: rootPending,
    runId: runPending,
    state: "pending",
    updatedAt: new Date(nowMs - 20 * 60_000).toISOString(),
  };

  let currentAct = makeAct([waitingThread]);
  let currentLinked = [];
  const listeners = new Set();
  const useLiveAct = () => {
    const [, bump] = React.useState(0);
    React.useEffect(() => {
      const fn = () => bump((n) => n + 1);
      listeners.add(fn);
      return () => { listeners.delete(fn); };
    }, []);
    return currentAct;
  };
  const pushState = (threads, linked) => {
    currentAct = makeAct(threads);
    currentLinked = linked;
    for (const fn of listeners) fn();
  };

  const screens = new Map();
  const client = {
    addScreen(entry) { screens.set(entry.id, entry); return () => screens.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const stop = contributeCatchupBoard(
    client,
    useLiveAct,
    () => inboxLive,
    () => ({ linkedBindings: currentLinked, runOpeners: new Map(), runOpenError: null }),
  );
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

    const assertNeutralPulse = (expectedText) => {
      const pulse = tree.root.findByProps({ testID: "gk-catchup-andon-pulse" });
      const pulseText = textContent(pulse);
      assert.equal(pulseText, expectedText);
      assert.doesNotMatch(pulseText, /Flowing|working/i);
    };

    // 1. Waiting-only agent -> "1 in progress"
    assertNeutralPulse("1 in progress");

    // 2. Masked non-viewer wait -> "1 in progress" and zero private leakage
    await act(async () => { pushState([maskedThread], [maskedBinding]); });
    assertNeutralPulse("1 in progress");
    assert.doesNotMatch(
      textContent(tree.toJSON()),
      /PrivatePulseStep901|PrivatePulseOutcome902|PrivatePulseBlocker903/,
    );

    // 3. Pending-only linked run -> "1 in progress"
    await act(async () => { pushState([pendingThread], [pendingBinding]); });
    assertNeutralPulse("1 in progress");

    // 4. Mixed actual-worker + waiting-only -> "2 in progress" (never claims "2 working" or "Flowing")
    await act(async () => { pushState([workingThread, waitingThread], []); });
    assertNeutralPulse("2 in progress");

    // 5. Mixed actual-worker + waiting + masked + pending -> "4 in progress" with zero leak
    await act(async () => {
      pushState([workingThread, waitingThread, maskedThread, pendingThread], [maskedBinding, pendingBinding]);
    });
    assertNeutralPulse("4 in progress");
    assert.doesNotMatch(
      textContent(tree.toJSON()),
      /PrivatePulseStep901|PrivatePulseOutcome902|PrivatePulseBlocker903/,
    );
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("mobile Andon pulse enforces 30m needs_you and 2h ready thresholds independently while preserving genuine immediate stops", { timeout: 10_000 }, async () => {
  const viewer = hex(7);
  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const opsChannel = "e1e2e3e4-1111-4111-8111-111111111111";
  const epoch = "e2e2e3e4-2222-4222-8222-222222222222";
  const nowMs = PINNED_NOW_MS;
  const nowSecs = PINNED_NOW_SECS;
  const rootMention = hex(911);
  const rootReady = hex(912);
  const rootBlocked = hex(913);
  const rootFailed = hex(914);
  const rootNeedsAgent = hex(915);
  const runReady = "99120000-0000-4000-8000-000000000012";
  const runFailed = "99140000-0000-4000-8000-000000000014";

  const makeMentionThread = (waitSecs) => ({
    root: rootMention,
    openable: true,
    workspaceKnown: true,
    startedAt: nowSecs - waitSecs - 60,
    lastAt: nowSecs - waitSecs,
    rootPreview: "Mention-only thread",
    lastPreview: "@you please check",
    agents: [],
  });
  const makeMentionInbox = (waitSecs) => ({
    status: "live",
    items: [
      {
        channel: opsChannel,
        root_id: rootMention,
        unread: true,
        latest_event_time: nowSecs - waitSecs,
        preview: "@you please check",
        owner_mention: {
          unread: true,
          event_time: nowSecs - waitSecs,
          author: hex(202),
          preview: "@you please check",
        },
      },
    ],
  });
  const makeReadyThread = (waitSecs) => ({
    root: rootReady,
    openable: true,
    workspaceKnown: true,
    startedAt: nowSecs - waitSecs - 600,
    lastAt: nowSecs - waitSecs,
    rootPreview: "Ready PR thread",
    lastPreview: "PR ready",
    agents: [],
  });
  const makeReadyBinding = (waitSecs) => ({
    viewer,
    epoch,
    channel: opsChannel,
    root: rootReady,
    runId: runReady,
    state: "succeeded",
    prUrl: "https://github.com/voltagecloud/ghost-kitchen/pull/912",
    review: {
      state: "open",
      merged: false,
      assignee: viewer,
      action: "review",
      head: "abcdef912",
      requestId: "req-912",
    },
    updatedAt: new Date(nowMs - waitSecs * 1000).toISOString(),
  });

  let currentAct = {
    status: "live",
    marker: { epoch, sequence: 1 },
    refreshedAt: nowMs,
    error: null,
    viewer,
    channels: [{ channel: opsChannel, name: "ops", canPost: true, threads: [makeMentionThread(10 * 60)] }],
  };
  let currentInbox = makeMentionInbox(10 * 60);
  let currentLinked = [];
  const listeners = new Set();
  const useLiveAct = () => {
    const [, bump] = React.useState(0);
    React.useEffect(() => {
      const fn = () => bump((n) => n + 1);
      listeners.add(fn);
      return () => { listeners.delete(fn); };
    }, []);
    return currentAct;
  };
  const pushState = (threads, inbox, linked) => {
    currentAct = {
      status: "live",
      marker: { epoch, sequence: currentAct.marker.sequence + 1 },
      refreshedAt: nowMs,
      error: null,
      viewer,
      channels: [{ channel: opsChannel, name: "ops", canPost: true, threads }],
    };
    currentInbox = inbox;
    currentLinked = linked;
    for (const fn of listeners) fn();
  };

  const screens = new Map();
  const client = {
    addScreen(entry) { screens.set(entry.id, entry); return () => screens.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const stop = contributeCatchupBoard(
    client,
    useLiveAct,
    () => currentInbox,
    () => ({ linkedBindings: currentLinked, runOpeners: new Map(), runOpenError: null }),
  );
  let tree = null;
  try {
    const Screen = screens.get(BOARD_SCREEN).Component;
    await act(async () => {
      tree = create(
        React.createElement(Screen, {
          theme,
          host: { id: "h1", label: "host" },
          layout: { compact: true, platform: "web" },
          navigation: { openAgent: () => {} },
          params: {},
        }),
      );
    });
    await act(async () => { await Promise.resolve(); });

    // 1. Fresh 10m mention-only needs_you stays calm on mobile (<30m threshold).
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" }).length, 0);

    // 2. Aged 45m mention-only needs_you triggers mobile pulse (>=30m threshold).
    await act(async () => {
      pushState([makeMentionThread(45 * 60)], makeMentionInbox(45 * 60), []);
    });
    let pulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(pulse.length, 1);
    assert.equal(textContent(pulse[0]), "oldest waiting 45m");
    assert.equal(pulse[0].props.style.color, theme.colors.statusWarning);

    // 3. Fresh 1h ready_to_check stays calm (<2h threshold).
    await act(async () => {
      pushState([makeReadyThread(60 * 60)], inboxLive, [makeReadyBinding(60 * 60)]);
    });
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" }).length, 0);

    // 4. Aged 2h 15m ready_to_check triggers mobile pulse (>=2h threshold).
    await act(async () => {
      pushState([makeReadyThread(135 * 60)], inboxLive, [makeReadyBinding(135 * 60)]);
    });
    pulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(pulse.length, 1);
    assert.match(textContent(pulse[0]), /oldest waiting 2h/);

    // 5. Mixed fresh buckets (10m mention + 1h ready) stay calm on mobile.
    await act(async () => {
      pushState(
        [makeMentionThread(10 * 60), makeReadyThread(60 * 60)],
        makeMentionInbox(10 * 60),
        [makeReadyBinding(60 * 60)],
      );
    });
    assert.equal(tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" }).length, 0);

    // 6. Mixed aged needs_you (45m >= 30m) + fresh ready (1h < 2h): oldestWaiting is 1h ready,
    //    yet the independent 30m needs_you threshold MUST still trigger mobile pulse + warning tone!
    await act(async () => {
      pushState(
        [makeMentionThread(45 * 60), makeReadyThread(60 * 60)],
        makeMentionInbox(45 * 60),
        [makeReadyBinding(60 * 60)],
      );
    });
    pulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(pulse.length, 1);
    assert.equal(textContent(pulse[0]), "oldest waiting 1h");
    assert.equal(pulse[0].props.style.color, theme.colors.statusWarning);

    // 7. Mixed fresh mention (10m < 30m) + aged ready (3h >= 2h) triggers mobile pulse.
    await act(async () => {
      pushState(
        [makeMentionThread(10 * 60), makeReadyThread(3 * 3600)],
        makeMentionInbox(10 * 60),
        [makeReadyBinding(3 * 3600)],
      );
    });
    pulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(pulse.length, 1);
    assert.equal(textContent(pulse[0]), "oldest waiting 3h");

    // 8. Genuine immediate stops (fresh 2m blocked agent, failed linked run, needs-you agent) fire immediately!
    await act(async () => {
      pushState(
        [
          {
            root: rootBlocked,
            openable: true,
            workspaceKnown: true,
            lastAt: nowSecs - 120,
            rootPreview: "Fresh blocked agent",
            lastPreview: "Blocked on secret",
            agents: [
              {
                pubkey: hex(0x913),
                name: "Deployer",
                owner: { pubkey: viewer, name: "You" },
                state: "blocked",
                source: "summary",
                at: nowSecs - 120,
                text: "Blocked",
              },
            ],
          },
        ],
        inboxLive,
        [],
      );
    });
    pulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(pulse.length, 1);
    assert.equal(textContent(pulse[0]), "1 stopped · oldest waiting 2m");
    assert.equal(pulse[0].props.style.color, theme.colors.statusDanger);

    await act(async () => {
      pushState(
        [
          {
            root: rootFailed,
            openable: true,
            workspaceKnown: true,
            lastAt: nowSecs - 120,
            rootPreview: "Fresh failed run",
            lastPreview: "Run failed",
            agents: [],
          },
        ],
        inboxLive,
        [
          {
            viewer,
            epoch,
            channel: opsChannel,
            root: rootFailed,
            runId: runFailed,
            state: "failed",
            blocker: "Tests failed",
            updatedAt: new Date(nowMs - 120_000).toISOString(),
          },
        ],
      );
    });
    pulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(pulse.length, 1);
    assert.equal(textContent(pulse[0]), "1 stopped · oldest waiting 2m");
    assert.equal(pulse[0].props.style.color, theme.colors.statusDanger);

    await act(async () => {
      pushState(
        [
          {
            root: rootNeedsAgent,
            openable: true,
            workspaceKnown: true,
            lastAt: nowSecs - 120,
            rootPreview: "Fresh needs-you agent",
            lastPreview: "Need approval",
            agents: [
              {
                pubkey: hex(0x915),
                name: "Architect",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                source: "summary",
                at: nowSecs - 120,
                text: "Approve plan?",
              },
            ],
          },
        ],
        inboxLive,
        [],
      );
    });
    pulse = tree.root.findAllByProps({ testID: "gk-catchup-mobile-pulse" });
    assert.equal(pulse.length, 1);
    assert.equal(textContent(pulse[0]), "1 stopped · oldest waiting 2m");
    assert.equal(pulse[0].props.style.color, theme.colors.statusDanger);
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});

test("SourceOfTruthBox dedupes against visible timing label so an older wait retains recent reply age while duplicate timestamps omit", { timeout: 10_000 }, async () => {
  const viewer = hex(7);
  const inboxLive = { status: "live", error: null, supported: true, items: [] };
  const opsChannel = "f1f2f3f4-1111-4111-8111-111111111111";
  const epoch = "f2f2f3f4-2222-4222-8222-222222222222";
  const nowMs = PINNED_NOW_MS;
  const nowSecs = PINNED_NOW_SECS;
  const rootDistinct = hex(921);
  const rootDuplicate = hex(922);

  const actSnap = {
    status: "live",
    marker: { epoch, sequence: 1 },
    refreshedAt: nowMs,
    error: null,
    viewer,
    channels: [
      {
        channel: opsChannel,
        name: "ops",
        canPost: true,
        threads: [
          // 1. Distinct timestamps: 5h needs-you wait + 1m teammate reply -> Row 1 shows "waiting 5h"
          //    and SourceOfTruthBox MUST retain "1m ago" (even though card.ageText is "1m ago").
          {
            root: rootDistinct,
            openable: true,
            workspaceKnown: true,
            startedAt: nowSecs - 6 * 3600,
            lastAt: nowSecs - 60,
            rootPreview: "Distinct wait and reply timestamp thread",
            lastPreview: "Teammate added fresh context",
            recentReplies: [
              {
                id: hex(0x921a),
                at: nowSecs - 60,
                author: { pubkey: hex(202), name: "Teammate" },
                preview: "Teammate added fresh context",
              },
            ],
            agents: [
              {
                pubkey: hex(0x921),
                name: "Reviewer",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                source: "summary",
                at: nowSecs - 5 * 3600,
                text: "Waiting on decision",
              },
            ],
          },
          // 2. Duplicate timestamps: 5h needs-you wait + 5h teammate reply -> Row 1 shows "waiting 5h"
          //    and SourceOfTruthBox omits duplicate "5h ago".
          {
            root: rootDuplicate,
            openable: true,
            workspaceKnown: true,
            startedAt: nowSecs - 6 * 3600,
            lastAt: nowSecs - 5 * 3600,
            rootPreview: "Duplicate wait and reply timestamp thread",
            lastPreview: "Original question text",
            recentReplies: [
              {
                id: hex(0x922a),
                at: nowSecs - 5 * 3600,
                author: { pubkey: hex(203), name: "TeammateB" },
                preview: "Original question text",
              },
            ],
            agents: [
              {
                pubkey: hex(0x922),
                name: "ReviewerB",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                source: "summary",
                at: nowSecs - 5 * 3600,
                text: "Waiting on decision",
              },
            ],
          },
          // 3. Sub-minute duplicate: 20s needs-you wait + 20s reply -> Row 1 shows "waiting now"
          //    and SourceOfTruthBox omits duplicate "now".
          {
            root: hex(924),
            openable: true,
            workspaceKnown: true,
            startedAt: nowSecs - 120,
            lastAt: nowSecs - 20,
            rootPreview: "Sub-minute duplicate wait and reply thread",
            lastPreview: "Fresh question text",
            recentReplies: [
              {
                id: hex(0x924a),
                at: nowSecs - 20,
                author: { pubkey: hex(205), name: "TeammateD" },
                preview: "Fresh question text",
              },
            ],
            agents: [
              {
                pubkey: hex(0x924),
                name: "ReviewerD",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                source: "summary",
                at: nowSecs - 20,
                text: "Need quick approval",
              },
            ],
          },
          // 4. Older wait + sub-minute reply: 5h wait + 20s reply -> Row 1 shows "waiting 5h"
          //    and SourceOfTruthBox MUST retain "now".
          {
            root: hex(925),
            openable: true,
            workspaceKnown: true,
            startedAt: nowSecs - 6 * 3600,
            lastAt: nowSecs - 20,
            rootPreview: "Older wait with sub-minute reply thread",
            lastPreview: "Just added fresh context",
            recentReplies: [
              {
                id: hex(0x925a),
                at: nowSecs - 20,
                author: { pubkey: hex(206), name: "TeammateE" },
                preview: "Just added fresh context",
              },
            ],
            agents: [
              {
                pubkey: hex(0x925),
                name: "ReviewerE",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                source: "summary",
                at: nowSecs - 5 * 3600,
                text: "Waiting on decision",
              },
            ],
          },
          // 5. Stopped 7h ago (complete all-stopped roster) + human reply 2m ago in done_today ->
          //    rendered timing shows trustworthy 7h completion age AND preserves visible 2m reply time.
          {
            root: hex(923),
            openable: true,
            workspaceKnown: true,
            startedAt: nowSecs - 8 * 3600,
            lastAt: nowSecs - 2 * 60,
            rootPreview: "Completed earlier with recent reply",
            lastPreview: "Looks good to ship",
            recentReplies: [
              {
                id: hex(0x923a),
                at: nowSecs - 2 * 60,
                author: { pubkey: hex(204), name: "TeammateC" },
                preview: "Looks good to ship",
              },
            ],
            agentFacts: {
              complete: true,
              allStopped: true,
              viewerOwnsAgent: true,
              lastSummaryAt: nowSecs - 7 * 3600,
              latest: {
                pubkey: hex(0x923),
                name: "BuilderC",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                source: "summary",
                at: nowSecs - 7 * 3600,
                text: "Build finished",
              },
              viewerBlocked: null,
              active: null,
            },
            agents: [
              {
                pubkey: hex(0x923),
                name: "BuilderC",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                source: "summary",
                at: nowSecs - 7 * 3600,
                text: "Build finished",
              },
            ],
          },
        ],
      },
    ],
  };

  const screens = new Map();
  const client = {
    addScreen(entry) { screens.set(entry.id, entry); return () => screens.delete(entry.id); },
    addSidebarHeaderItem() { return () => {}; },
    rpc(contract) {
      if (contract.name === "channels.catchup.state") {
        return Promise.resolve({ checked: {}, watermarks: {}, updatedAt: nowMs, orderUp: null });
      }
      throw new Error(`Unexpected RPC ${contract.name}`);
    },
  };
  const stop = contributeCatchupBoard(
    client,
    () => actSnap,
    () => inboxLive,
    () => ({ linkedBindings: [], runOpeners: new Map(), runOpenError: null }),
  );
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

    const distinctCard = tree.root.findByProps({
      testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${rootDistinct}`,
    });
    const distinctText = textContent(distinctCard);
    assert.match(distinctText, /waiting 5h/);
    const distinctSource = distinctCard.findByProps({ testID: "gk-catchup-source-of-truth" });
    assert.match(textContent(distinctSource), /#ops reply · Teammate · 1m ago/);

    const duplicateCard = tree.root.findByProps({
      testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${rootDuplicate}`,
    });
    const duplicateText = textContent(duplicateCard);
    assert.match(duplicateText, /waiting 5h/);
    const duplicateSource = duplicateCard.findByProps({ testID: "gk-catchup-source-of-truth" });
    assert.match(textContent(duplicateSource), /#ops reply · TeammateB/);
    assert.doesNotMatch(textContent(duplicateSource), /5h ago/);

    const subMinuteDupCard = tree.root.findByProps({
      testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${hex(924)}`,
    });
    assert.match(textContent(subMinuteDupCard), /waiting now/);
    const subMinuteDupSource = subMinuteDupCard.findByProps({ testID: "gk-catchup-source-of-truth" });
    assert.match(textContent(subMinuteDupSource), /#ops reply · TeammateD/);
    assert.doesNotMatch(textContent(subMinuteDupSource), /· now/);

    const subMinuteDistinctCard = tree.root.findByProps({
      testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${hex(925)}`,
    });
    assert.match(textContent(subMinuteDistinctCard), /waiting 5h/);
    const subMinuteDistinctSource = subMinuteDistinctCard.findByProps({ testID: "gk-catchup-source-of-truth" });
    assert.match(textContent(subMinuteDistinctSource), /#ops reply · TeammateE · now/);

    const completedWithReplyCard = tree.root.findByProps({
      testID: `gk-catchup-card-v1:${viewer}:${opsChannel}:${hex(923)}`,
    });
    const completedTiming = completedWithReplyCard.findByProps({ testID: "gk-catchup-card-timing" });
    assert.equal(textContent(completedTiming), "done 7h ago · updated 2m ago");
  } finally {
    if (tree) await act(async () => { tree.unmount(); });
    stop();
  }
});
