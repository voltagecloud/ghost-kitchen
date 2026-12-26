import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import {
  boardSidebarLabel,
  buildGhostKitchenCatchupBoard,
  cleanReceiptText,
  groupCatchupCards,
  indexVerifiedLinkedBindings,
  observeThreadWatermark,
  sanitizeExternalUrl,
  scopedThreadCheckKey,
} from "./channels/shared/catchup-board.mjs";
import { summarize } from "./channels/server/activity.mjs";
import {
  MAX_RESPONSE_BYTES,
  MAX_STORE_ENTRIES,
  RETENTION_MS,
  createCatchupStore,
  pruneChecked,
  readCatchupStateFile,
  readOrderUpSummary,
  resolveLoopbackOrderUpOrigin,
  serializeWrite,
} from "./channels/server/catchup.mjs";

const NOW = Date.parse("2026-12-25T20:00:00Z");
const NOW_SECS = Math.floor(NOW / 1000);
const DAY_START = Date.parse("2026-12-25T05:00:00Z");
const hex = (n) => n.toString(16).padStart(64, "0");
const viewer = hex(0xa);
const otherViewer = hex(0xb);
const sam = hex(0xc);
const opsChannel = "11111111-1111-4111-8111-111111111111";
const engChannel = "22222222-2222-4222-8222-222222222222";
const guestChannel = "33333333-3333-4333-8333-333333333333";
const runA = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const runB = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const epoch = "epoch-1";

test("cleanReceiptText, sanitizeExternalUrl, and scopedThreadCheckKey enforce strict hygiene", () => {
  assert.equal(cleanReceiptText("  \n "), null);
  assert.equal(
    cleanReceiptText("## Renewal\n- Recommends **Option B** [doc](https://example.com/doc)\n```txt\nraw\n```"),
    "Renewal · Recommends Option B doc · [code]",
  );
  assert.equal(sanitizeExternalUrl("https://github.com/tee8z/order-up/pull/265"), "https://github.com/tee8z/order-up/pull/265");
  assert.equal(sanitizeExternalUrl("javascript:alert(1)"), null);
  assert.equal(sanitizeExternalUrl("https://user:secret@example.com/"), null);

  assert.equal(
    scopedThreadCheckKey(viewer, opsChannel, hex(1)),
    `v1:${viewer}:${opsChannel}:${hex(1)}`,
  );
  assert.equal(scopedThreadCheckKey("not-hex", opsChannel, hex(1)), null);
  assert.equal(scopedThreadCheckKey(viewer, "not-uuid", hex(1)), null);
});

test("buildGhostKitchenCatchupBoard handles non-software channels, personas, preserved decisions/mentions, checked->done_today, and re-surfacing", () => {
  const activity = {
    status: "live",
    marker: { epoch, sequence: 1 },
    refreshedAt: NOW,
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
            messages: 4,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 120,
            lastAuthor: hex(101),
            lastPreview: "Waiting on your sign-off for Q1 vendor renewal.",
            rootPreview: "Q1 vendor renewal options",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "needs-you",
                reason: "",
                source: "summary",
                at: NOW_SECS - 120,
                text: "Option B saves $4k/yr — approve before sending?",
              },
            ],
          },
          {
            root: hex(2),
            messages: 3,
            people: ["You", "Pointman"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 60,
            lastAuthor: hex(102),
            lastPreview: "Comparing 4 insurance quotes...",
            rootPreview: "Annual policy audit",
            agents: [
              {
                pubkey: hex(102),
                name: "Pointman",
                owner: { pubkey: viewer, name: "You" },
                state: "working",
                reason: "",
                source: "summary",
                at: NOW_SECS - 60,
                text: "Extracting exclusions from PDF #3",
              },
            ],
          },
          {
            root: hex(3),
            messages: 2,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 300,
            lastAuthor: hex(101),
            lastPreview: "Board deck draft ready in Drive.",
            rootPreview: "Draft Q1 board update",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: NOW_SECS - 300,
                text: "Drafted 8 slides with updated metrics.",
              },
            ],
          },
          {
            root: hex(4),
            messages: 2,
            people: ["You", "Forger"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 1800,
            lastAuthor: hex(101),
            lastPreview: "Sent calendar holds.",
            rootPreview: "Schedule offsite",
            agents: [
              {
                pubkey: hex(101),
                name: "Forger",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: NOW_SECS - 1800,
                text: "Calendar invites sent to 5 attendees.",
              },
            ],
          },
          {
            root: hex(5),
            messages: 2,
            people: ["You", "Sam"],
            starter: { pubkey: sam, name: "Sam" },
            participants: [{ pubkey: sam, name: "Sam" }],
            openable: true,
            lastAt: NOW_SECS - 900,
            lastAuthor: sam,
            lastPreview: "@You can you review the budget?",
            rootPreview: "Q1 budget question",
            agents: [],
          },
        ],
      },
    ],
  };

  const decisionKey = scopedThreadCheckKey(viewer, opsChannel, hex(1));
  const checkedKey = scopedThreadCheckKey(viewer, opsChannel, hex(4));
  const mentionKey = scopedThreadCheckKey(viewer, opsChannel, hex(5));
  const model = buildGhostKitchenCatchupBoard({
    activity,
    inbox: {
      status: "live",
      items: [
        {
          channel: opsChannel,
          root_id: hex(5),
          latest_event_time: NOW_SECS - 900,
          preview: "@You can you review the budget?",
          unread: true,
          owner_mention: { unread: true, event_time: NOW_SECS - 900, preview: "@You can you review the budget?" },
        },
      ],
    },
    orderUp: null,
    catchupState: {
      checked: {
        // Checkmarks on a decision or unread owner mention must NEVER clear them from needs_you!
        [decisionKey]: NOW,
        [mentionKey]: NOW,
        [checkedKey]: NOW - 600_000,
      },
    },
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });

  assert.equal(model.orderUpReachable, false);
  assert.equal(model.hasPersonaActors, true);
  assert.equal(model.counts.needs_you, 2); // hex(1) decision + hex(5) unread owner mention preserved!
  assert.equal(model.counts.in_progress, 1);
  assert.equal(model.counts.ready_to_check, 1);
  assert.equal(model.counts.done_today, 1);
  assert.equal(boardSidebarLabel(model.counts), "Board · 2 needs you · 1 check");

  // Persona swim-lane grouping exposes Forger and Pointman lanes cleanly.
  const byPersona = groupCatchupCards(model.cards, "actor");
  assert.ok(byPersona.some((l) => l.label === "Forger"));
  assert.ok(byPersona.some((l) => l.label === "Pointman"));

  // Newer reply after checkedAt automatically re-surfaces thread hex(4) to ready_to_check.
  const updatedActivity = structuredClone(activity);
  updatedActivity.channels[0].threads[3].lastAt = NOW_SECS - 30;
  const resurfaced = buildGhostKitchenCatchupBoard({
    activity: updatedActivity,
    inbox: { status: "live", items: [] },
    orderUp: null,
    catchupState: { checked: { [checkedKey]: NOW - 600_000 } },
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  assert.equal(resurfaced.counts.ready_to_check, 3); // hex(3), hex(4) resurfaced, hex(5)
  assert.equal(resurfaced.counts.done_today, 0);
});

test("indexVerifiedLinkedBindings drops denied/guest, cross-viewer, stale, and ambiguous bindings while keeping verified links", () => {
  const activity = {
    status: "live",
    marker: { epoch, sequence: 2 },
    refreshedAt: NOW,
    error: null,
    viewer,
    channels: [
      {
        directory: "gk",
        path: "/workspaces/gk",
        channel: engChannel,
        name: "ghost-kitchen",
        canPost: true,
        people: ["You"],
        threads: [
          {
            root: hex(10),
            messages: 3,
            people: ["You", "Brokkr"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 180,
            lastAuthor: hex(201),
            lastPreview: "Finished implementation",
            rootPreview: "Catch-up board work",
            agents: [
              {
                pubkey: hex(201),
                name: "Brokkr",
                owner: { pubkey: sam, name: "Sam" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: NOW_SECS - 180,
                text: "Plugin suite passing.",
              },
            ],
          },
        ],
      },
      {
        directory: "guest",
        path: "/workspaces/guest",
        channel: guestChannel,
        name: "external",
        canPost: false,
        people: ["You"],
        threads: [
          {
            root: hex(20),
            messages: 1,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 100,
            lastAuthor: viewer,
            lastPreview: "Guest thread",
            rootPreview: "Guest thread",
            agents: [],
          },
        ],
      },
    ],
  };

  // Denied (canPost:false), cross-viewer, wrong epoch, and ambiguous duplicate bindings are all dropped.
  const bindings = [
    // Valid verified binding on writable channel:
    {
      viewer,
      epoch,
      channel: engChannel,
      root: hex(10),
      runId: runA,
      state: "succeeded",
      prUrl: "https://github.com/tee8z/order-up/pull/265",
      outcome: "PR #265 verified.",
      updatedAt: new Date(NOW - 120_000).toISOString(),
    },
    // Denied guest channel (canPost: false):
    {
      viewer,
      epoch,
      channel: guestChannel,
      root: hex(20),
      runId: runB,
      state: "waiting",
      blocker: "Secret decision",
    },
    // Cross-viewer binding:
    {
      viewer: otherViewer,
      epoch,
      channel: engChannel,
      root: hex(11),
      runId: "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
      state: "running",
    },
    // Stale epoch binding:
    {
      viewer,
      epoch: "old-epoch",
      channel: engChannel,
      root: hex(12),
      runId: "dddddddd-dddd-4ddd-8ddd-dddddddddddd",
      state: "running",
    },
  ];

  const verified = indexVerifiedLinkedBindings(bindings, activity, NOW_SECS);
  assert.equal(verified.size, 1);
  assert.equal(verified.get(`${engChannel}:${hex(10)}`)?.runId, runA);

  // Ambiguous duplicate runId drops BOTH entries.
  const ambiguous = indexVerifiedLinkedBindings(
    [
      bindings[0],
      { ...bindings[0], root: hex(99) },
    ],
    activity,
    NOW_SECS,
  );
  assert.equal(ambiguous.size, 0);

  // Stale activity (status:stale OR old refreshedAt) drops ALL bindings.
  assert.equal(
    indexVerifiedLinkedBindings([bindings[0]], { ...activity, status: "stale" }, NOW_SECS).size,
    0,
  );
  assert.equal(
    indexVerifiedLinkedBindings([bindings[0]], { ...activity, refreshedAt: NOW - 300_000 }, NOW_SECS).size,
    0,
  );

  // Verified binding folds PR URL & metadata onto Brokkr's card; guest thread stays clean without secret blocker.
  const model = buildGhostKitchenCatchupBoard({
    activity,
    inbox: { status: "live", items: [] },
    linkedBindings: bindings,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  const brokkrCard = model.cards.find((c) => c.root === hex(10));
  assert.equal(brokkrCard?.actor?.name, "Brokkr");
  assert.equal(brokkrCard?.prUrl, "https://github.com/tee8z/order-up/pull/265");
  assert.equal(brokkrCard?.orderUpRunId, runA);
  const guestCard = model.cards.find((c) => c.root === hex(20));
  assert.equal(guestCard?.orderUpRunId, null);
  assert.equal(guestCard?.bucket, "ready_to_check");

  // Negative control: two distinct threads citing the exact same ticket text ("LAB-479") with
  // no server-verified binding MUST NOT link to any Order Up run or PR via text parsing!
  const twoThreadsSameTicket = {
    ...activity,
    channels: [
      {
        ...activity.channels[0],
        threads: [
          { ...activity.channels[0].threads[0], root: hex(31), rootPreview: "Discussing LAB-479 plan", lastPreview: "LAB-479 notes" },
          { ...activity.channels[0].threads[0], root: hex(32), rootPreview: "Follow-up on LAB-479", lastPreview: "LAB-479 copy" },
        ],
      },
    ],
  };
  const unboundModel = buildGhostKitchenCatchupBoard({
    activity: twoThreadsSameTicket,
    inbox: { status: "live", items: [] },
    linkedBindings: null,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  assert.equal(unboundModel.cards.length, 2);
  for (const card of unboundModel.cards) {
    assert.equal(card.orderUpRunId, null);
    assert.equal(card.prUrl, null);
  }
});

test("bounded loopback summary probe refuses redirects, non-loopback/path URLs, and oversized responses", async () => {
  assert.equal(resolveLoopbackOrderUpOrigin({}), null);
  assert.equal(resolveLoopbackOrderUpOrigin({ ORDER_UP_SERVER_API: "https://127.0.0.1:8741" }), null);
  assert.equal(resolveLoopbackOrderUpOrigin({ ORDER_UP_SERVER_API: "http://example.com:8741" }), null);
  assert.equal(resolveLoopbackOrderUpOrigin({ ORDER_UP_SERVER_API: "http://user:pass@127.0.0.1:8741" }), null);
  assert.equal(resolveLoopbackOrderUpOrigin({ ORDER_UP_SERVER_API: "http://127.0.0.1:8741/subpath" }), null);
  assert.equal(resolveLoopbackOrderUpOrigin({ ORDER_UP_SERVER_API: "http://127.0.0.1:8741" }), "http://127.0.0.1:8741");

  // Verifies redirect: "error", X-Order-Up-Local header, and token forwarding.
  let seenInit = null;
  let seenUrl = null;
  const ok = await readOrderUpSummary({
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_API_TOKEN: "tok123" },
    fetchImpl: async (url, init) => {
      seenUrl = url;
      seenInit = init;
      return {
        ok: true,
        text: async () => JSON.stringify({ needsYouCount: 2, hostAlias: "voltage", fleetEnabled: true }),
      };
    },
  });
  assert.equal(seenUrl, "http://127.0.0.1:8741/api/v1/summary");
  assert.equal(seenInit.redirect, "error");
  assert.equal(seenInit.headers["X-Order-Up-Local"], "1");
  assert.equal(seenInit.headers["X-Order-Up-Token"], "tok123");
  assert.equal(ok?.reachable, true);
  assert.equal(ok?.summary?.needsYouCount, 2);

  // Malformed or missing needsYouCount on 200 OK returns reachable:true with summary:null (never false zero).
  for (const badBody of [{}, { needsYouCount: -1 }, { needsYouCount: 1.5 }, { needsYouCount: "0" }]) {
    const malformed = await readOrderUpSummary({
      env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
      fetchImpl: async () => ({
        ok: true,
        text: async () => JSON.stringify(badBody),
      }),
    });
    assert.equal(malformed?.reachable, true);
    assert.equal(malformed?.summary, null);
  }

  // Genuine zero is preserved as summary.needsYouCount === 0.
  const zero = await readOrderUpSummary({
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    fetchImpl: async () => ({
      ok: true,
      text: async () => JSON.stringify({ needsYouCount: 0, hostAlias: "lab", fleetEnabled: false }),
    }),
  });
  assert.equal(zero?.reachable, true);
  assert.equal(zero?.summary?.needsYouCount, 0);

  // Oversized response (> MAX_RESPONSE_BYTES) fails open to null.
  const oversized = await readOrderUpSummary({
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    maxBytes: 64,
    fetchImpl: async () => ({
      ok: true,
      body: (async function* () {
        yield Buffer.alloc(128, "a");
      })(),
    }),
  });
  assert.equal(oversized, null);
  assert.equal(MAX_RESPONSE_BYTES, 512 * 1024);
});

test("server catchup store requires currentActivity, isolates viewers, preserves corrupt files, handles same-second watermarks, and prunes", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "gk-catchup-"));
  const stateFile = path.join(dir, "buzz-catchup-state.json");
  try {
    // Missing currentActivity callback is rejected at construction (no membership bypass).
    assert.throws(
      () => createCatchupStore({ owner: viewer, stateFile, env: {}, now: () => NOW }),
      /requires a currentActivity/,
    );

    const liveSnapshotA = {
      status: "live",
      refreshedAt: NOW,
      viewer,
      channels: [
        {
          channel: opsChannel,
          threads: [
            { root: hex(1), lastAt: NOW_SECS - 60, messages: 2, recentReplies: [{ id: hex(501), at: NOW_SECS - 60, preview: "Reply 1" }], agents: [] },
            { root: hex(2), lastAt: NOW_SECS - 120, messages: 1, agents: [] },
          ],
        },
      ],
    };
    const liveSnapshotB = {
      status: "live",
      refreshedAt: NOW,
      viewer: otherViewer,
      channels: [
        {
          channel: opsChannel,
          threads: [
            { root: hex(1), lastAt: NOW_SECS - 3, messages: 1, agents: [] },
          ],
        },
      ],
    };
    let currentA = liveSnapshotA;
    const storeA = createCatchupStore({
      owner: viewer,
      currentActivity: () => currentA,
      stateFile,
      env: {},
      now: () => NOW,
    });
    const storeB = createCatchupStore({
      owner: otherViewer,
      currentActivity: () => liveSnapshotB,
      stateFile,
      env: {},
      now: () => NOW,
    });

    // Unauthorized channel/thread rejected.
    await assert.rejects(
      () => storeA.check({ channel: guestChannel, root: hex(99), checkedAtMs: NOW }),
      /not in an authorized channel/,
    );

    // Future timestamp is clamped to observed thread activity so it can NEVER mask newer replies.
    const clamped = await storeA.check({
      channel: opsChannel,
      root: hex(1),
      checkedAtMs: NOW + 365 * 24 * 60 * 60 * 1000,
    });
    assert.equal(clamped.checkedAtMs, (NOW_SECS - 60) * 1000);
    assert.ok(clamped.watermarkId, "persists observed watermarkId");

    // History expiry (older root drops from rolling 24h message count: messages 2 -> 1)
    // with NO new reply must NOT spuriously resurface the checked card!
    const stateBeforeSecondReply = await storeA.state();
    const modelChecked = buildGhostKitchenCatchupBoard({
      activity: currentA,
      catchupState: stateBeforeSecondReply,
      nowMs: NOW,
      localDayStartMs: DAY_START,
    });
    assert.equal(modelChecked.cards.find((c) => c.root === hex(1))?.bucket, "done_today");

    const afterHistoryExpiry = {
      ...liveSnapshotA,
      channels: [
        {
          channel: opsChannel,
          threads: [
            {
              root: hex(1),
              lastAt: NOW_SECS - 60,
              messages: 1, // Rolled down when yesterday's root expired out of 24h window.
              recentReplies: [{ id: hex(501), at: NOW_SECS - 60, preview: "Reply 1" }],
              agents: [],
            },
            { root: hex(2), lastAt: NOW_SECS - 120, messages: 1, agents: [] },
          ],
        },
      ],
    };
    const modelAfterExpiry = buildGhostKitchenCatchupBoard({
      activity: afterHistoryExpiry,
      catchupState: stateBeforeSecondReply,
      nowMs: NOW,
      localDayStartMs: DAY_START,
    });
    assert.equal(modelAfterExpiry.cards.find((c) => c.root === hex(1))?.bucket, "done_today");

    // Distinct same-second reply with UNCHANGED message count (messages: 2) and full 64-hex IDs
    // sharing the first 32 characters (`hex(501)` vs `hex(502)`) MUST resurface!
    currentA = {
      ...liveSnapshotA,
      channels: [
        {
          channel: opsChannel,
          threads: [
            {
              root: hex(1),
              lastAt: NOW_SECS - 60, // IDENTICAL creation second!
              messages: 2, // UNCHANGED count!
              recentReplies: [
                { id: hex(502), at: NOW_SECS - 60, preview: "Second reply in same second" },
                { id: hex(501), at: NOW_SECS - 60, preview: "Reply 1" },
              ],
              agents: [],
            },
            { root: hex(2), lastAt: NOW_SECS - 120, messages: 1, agents: [] },
          ],
        },
      ],
    };
    const modelSameSecond = buildGhostKitchenCatchupBoard({
      activity: currentA,
      catchupState: stateBeforeSecondReply,
      nowMs: NOW,
      localDayStartMs: DAY_START,
    });
    const resurfacedCard = modelSameSecond.cards.find((c) => c.root === hex(1));
    assert.equal(resurfacedCard?.bucket, "ready_to_check");
    assert.match(resurfacedCard?.receipt ?? "", /Second reply in same second/);

    await Promise.all([
      storeA.check({ channel: opsChannel, root: hex(2), checkedAtMs: NOW - 120_000 }),
      storeB.check({ channel: opsChannel, root: hex(1), checkedAtMs: NOW - 3_000 }),
    ]);

    const stateA = await storeA.state();
    const stateB = await storeB.state();
    assert.equal(Object.keys(stateA.checked).length, 2);
    assert.equal(Object.keys(stateB.checked).length, 1);
    assert.equal(stateA.checked[scopedThreadCheckKey(viewer, opsChannel, hex(1))], (NOW_SECS - 60) * 1000);
    assert.equal(stateA.checked[scopedThreadCheckKey(otherViewer, opsChannel, hex(1))], undefined);
    assert.equal(stateB.checked[scopedThreadCheckKey(otherViewer, opsChannel, hex(1))], NOW - 3_000);

    // Monotonic check returns effective stored timestamp.
    const older = await storeA.check({ channel: opsChannel, root: hex(1), checkedAtMs: NOW - 500_000 });
    assert.equal(older.checkedAtMs, (NOW_SECS - 60) * 1000);

    await storeA.uncheck({ channel: opsChannel, root: hex(1) });
    const afterUncheck = await storeA.state();
    assert.equal(afterUncheck.checked[scopedThreadCheckKey(viewer, opsChannel, hex(1))], undefined);
    assert.equal(afterUncheck.watermarks[scopedThreadCheckKey(viewer, opsChannel, hex(1))], undefined);
    // Viewer B's entry is untouched.
    assert.equal((await storeB.state()).checked[scopedThreadCheckKey(otherViewer, opsChannel, hex(1))], NOW - 3_000);

    // Failed write does not emit unhandledRejection.
    let unhandled = 0;
    const onUnhandled = () => { unhandled += 1; };
    process.on("unhandledRejection", onUnhandled);
    try {
      await assert.rejects(() => serializeWrite(stateFile, async () => { throw new Error("disk full"); }), /disk full/);
      await new Promise((r) => setTimeout(r, 20));
      assert.equal(unhandled, 0);
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }

    // Legacy viewer-scoped state file (v1 checked map with NO watermarks field) loads cleanly,
    // filters out other viewers and unauthorized channels, preserves existing entries on upgrade write.
    const legacyFile = path.join(dir, "legacy-state.json");
    const legacyKeyA = scopedThreadCheckKey(viewer, opsChannel, hex(1));
    const legacyKeyOther = scopedThreadCheckKey(otherViewer, opsChannel, hex(1));
    const legacyKeyRevoked = scopedThreadCheckKey(viewer, guestChannel, hex(99));
    await writeFile(
      legacyFile,
      JSON.stringify({
        checked: {
          [legacyKeyA]: (NOW_SECS - 60) * 1000,
          [legacyKeyOther]: (NOW_SECS - 30) * 1000,
          [legacyKeyRevoked]: (NOW_SECS - 20) * 1000,
        },
        updatedAt: NOW - 10_000,
      }),
      "utf8",
    );
    const legacyStore = createCatchupStore({
      owner: viewer,
      currentActivity: () => liveSnapshotA,
      stateFile: legacyFile,
      env: {},
      now: () => NOW,
    });
    const legacyRead = await legacyStore.state();
    assert.deepEqual(legacyRead.checked, { [legacyKeyA]: (NOW_SECS - 60) * 1000 });
    assert.deepEqual(legacyRead.watermarks, {});
    // Upgrading via a new check on hex(2) preserves legacyKeyA and viewer B's persisted entry on disk.
    await legacyStore.check({ channel: opsChannel, root: hex(2), checkedAtMs: (NOW_SECS - 120) * 1000 });
    const upgradedRead = await legacyStore.state();
    assert.equal(upgradedRead.checked[legacyKeyA], (NOW_SECS - 60) * 1000);
    assert.equal(upgradedRead.checked[scopedThreadCheckKey(viewer, opsChannel, hex(2))], (NOW_SECS - 120) * 1000);
    const upgradedDisk = JSON.parse(await readFile(legacyFile, "utf8"));
    assert.equal(upgradedDisk.checked[legacyKeyOther], (NOW_SECS - 30) * 1000);

    // Corrupt file refuses silent overwrite and preserves bytes.
    const corruptFile = path.join(dir, "corrupt.json");
    await writeFile(corruptFile, "{broken", "utf8");
    const corruptStore = createCatchupStore({
      owner: viewer,
      currentActivity: () => liveSnapshotA,
      stateFile: corruptFile,
      env: {},
      now: () => NOW,
    });
    await assert.rejects(() => corruptStore.check({ channel: opsChannel, root: hex(1), checkedAtMs: NOW }));
    assert.equal(await readFile(corruptFile, "utf8"), "{broken");

    // Pruning caps at MAX_STORE_ENTRIES and drops entries older than RETENTION_MS.
    const raw = {};
    for (let i = 0; i < MAX_STORE_ENTRIES + 15; i += 1) raw[`v1:${viewer}:${opsChannel}:${hex(i + 1)}`] = NOW - i * 1_000;
    raw[`v1:${viewer}:${opsChannel}:${hex(9999)}`] = NOW - RETENTION_MS - 1_000;
    const pruned = pruneChecked(raw, NOW);
    assert.equal(Object.keys(pruned).length, MAX_STORE_ENTRIES);
    assert.equal(pruned[`v1:${viewer}:${opsChannel}:${hex(9999)}`], undefined);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("review regressions: internal worker filtering, newest-first receipts, paused agents, truncated mentions, pubkey grouping, and binding normalization", () => {
  const revokedChannel = "99999999-9999-4999-8999-999999999999";
  const scoutMine = hex(0x701);
  const scoutTheirs = hex(0x702);

  const activity = {
    status: "live",
    marker: { epoch: "ep-9", sequence: 4 },
    refreshedAt: NOW,
    error: null,
    viewer,
    channels: [
      {
        channel: opsChannel,
        name: "ops",
        slug: "ops",
        canPost: true,
        threads: [
          // 1. Recent kind-9 internal Order Up worker root must be excluded from cards & sidebar.
          {
            root: hex(81),
            openable: true,
            workspaceKnown: true,
            lastAt: NOW_SECS - 20,
            rootPreview: "[order-up-worker run=abc123] Internal coding job",
            lastPreview: "Worker output",
            agents: [],
          },
          // 2. Older reply-only / unresolved root (`workspaceKnown: false`) must be excluded.
          {
            root: hex(82),
            openable: true,
            workspaceKnown: false,
            lastAt: NOW_SECS - 30,
            rootPreview: "",
            lastPreview: "Reply in unknown root",
            agents: [],
          },
          // 3. Unopenable thread (`openable: false`) must be excluded.
          {
            root: hex(83),
            openable: false,
            workspaceKnown: true,
            lastAt: NOW_SECS - 35,
            rootPreview: "Internal job log",
            lastPreview: "Hidden log line",
            agents: [],
          },
          // 4. Newest-first recentReplies + newer reply beats older agent summary.
          {
            root: hex(84),
            openable: true,
            workspaceKnown: true,
            lastAt: NOW_SECS - 40,
            rootPreview: "Slide deck review",
            lastPreview: "Found discrepancy on slide 4",
            recentReplies: [
              { id: hex(902), at: NOW_SECS - 40, preview: "Found discrepancy on slide 4" },
              { id: hex(901), at: NOW_SECS - 200, preview: "Earlier draft reply" },
            ],
            agents: [
              {
                pubkey: scoutMine,
                name: "Scout",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: NOW_SECS - 180,
                text: "Older summary: deck looks ready",
              },
            ],
          },
          // 5. Paused thread with a fresh working agent must NOT classify as in_progress.
          //    Uses the real wire contract `person = { pubkey, name }` (no `.you` or `.at`).
          {
            root: hex(85),
            openable: true,
            workspaceKnown: true,
            lastAt: NOW_SECS - 50,
            rootPreview: "Paused rollout check",
            lastPreview: "Standing by",
            paused: { pubkey: viewer, name: "Taylor" },
            agents: [
              {
                pubkey: scoutTheirs,
                name: "Scout",
                owner: { pubkey: otherViewer, name: "Sam" },
                state: "working",
                reason: "",
                source: "summary",
                at: NOW_SECS - 50,
                text: "Running checks...",
              },
            ],
          },
          // 6. Multi-agent thread with reversed roster order: second stopped agent has a newer correction,
          //    and root contains hex letters (`dead`) for case-normalization check.
          {
            root: hex(0xdead),
            openable: true,
            workspaceKnown: true,
            lastAt: NOW_SECS - 25,
            rootPreview: "Multi-agent pricing review",
            lastPreview: "Initial pricing sheet",
            agents: [
              {
                pubkey: hex(0x703),
                name: "Alpha",
                owner: { pubkey: viewer, name: "You" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: NOW_SECS - 200,
                text: "Older summary from Alpha",
              },
              {
                pubkey: hex(0x704),
                name: "Beta",
                owner: { pubkey: otherViewer, name: "Sam" },
                state: "stopped",
                reason: "",
                source: "summary",
                at: NOW_SECS - 25,
                text: "Newer correction from Beta: tier 2 cap is $500",
              },
            ],
          },
        ],
      },
    ],
  };

  // Truncated channel: live unread owner mention for an older thread NOT in activity.channels[0].threads,
  // plus mentions for EVERY excluded root (`81` worker, `82` unresolved, `83` unopenable) which MUST NOT
  // leak through the fallback, plus a mention for a revoked channel (which must NOT be resurrected).
  const inbox = {
    status: "live",
    error: null,
    supported: true,
    items: [
      {
        channel: opsChannel,
        root_id: hex(81),
        preview: "[order-up-worker run=abc123] Internal coding job",
        latest_event_time: NOW_SECS - 18,
        owner_mention: { unread: true, event_id: hex(911), event_time: NOW_SECS - 18, preview: "@you worker ping" },
      },
      {
        channel: opsChannel,
        root_id: hex(82),
        preview: "Reply in unknown root",
        latest_event_time: NOW_SECS - 17,
        owner_mention: { unread: true, event_id: hex(912), event_time: NOW_SECS - 17, preview: "@you unresolved root" },
      },
      {
        channel: opsChannel,
        root_id: hex(83),
        preview: "Hidden log line",
        latest_event_time: NOW_SECS - 16,
        owner_mention: { unread: true, event_id: hex(913), event_time: NOW_SECS - 16, preview: "@you unopenable root" },
      },
      {
        channel: opsChannel,
        root_id: hex(86),
        preview: "Old Q4 budget thread",
        latest_event_time: NOW_SECS - 15,
        owner_mention: {
          unread: true,
          event_id: hex(903),
          event_time: NOW_SECS - 15,
          preview: "@you please confirm budget sign-off",
        },
      },
      {
        channel: revokedChannel,
        root_id: hex(87),
        preview: "Revoked secret channel",
        latest_event_time: NOW_SECS - 10,
        owner_mention: {
          unread: true,
          event_id: hex(904),
          event_time: NOW_SECS - 10,
          preview: "Should never appear",
        },
      },
    ],
  };

  const model = buildGhostKitchenCatchupBoard({
    activity,
    inbox,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });

  // Internal worker, unresolved root, unopenable thread (even with live inbox mentions!), and revoked-channel mention are ALL excluded.
  const roots = model.cards.map((c) => c.root);
  assert.ok(!roots.includes(hex(81)), "internal worker root excluded even with live mention");
  assert.ok(!roots.includes(hex(82)), "unresolved root excluded even with live mention");
  assert.ok(!roots.includes(hex(83)), "unopenable thread excluded even with live mention");
  assert.ok(!roots.includes(hex(87)), "revoked channel mention excluded");
  assert.equal(model.cards.length, 4);

  // Multi-agent receipt & attribution select the newer second agent (Beta), not older Alpha.
  const multiCard = model.cards.find((c) => c.root === hex(0xdead));
  assert.equal(multiCard?.bucket, "ready_to_check");
  assert.equal(multiCard?.receipt, "Newer correction from Beta: tier 2 cap is $500");
  assert.equal(multiCard?.actor?.name, "Beta");

  // Newest reply wins over older agent summary & older reply in newest-first recentReplies.
  const slideCard = model.cards.find((c) => c.root === hex(84));
  assert.equal(slideCard?.bucket, "ready_to_check");
  assert.equal(slideCard?.receipt, "Found discrepancy on slide 4");

  // Paused thread with fresh working summary is NOT in_progress; derives "you" from `paused.pubkey === viewer`
  // and falls back to `paused.name` when paused by another human (wire contract `{ pubkey, name }`).
  const pausedCard = model.cards.find((c) => c.root === hex(85));
  assert.equal(pausedCard?.bucket, "ready_to_check");
  assert.match(pausedCard?.statusLine ?? "", /Paused by you/);

  const pausedByOtherActivity = structuredClone(activity);
  pausedByOtherActivity.channels[0].threads[4].paused = { pubkey: otherViewer, name: "Graham" };
  const pausedByOtherModel = buildGhostKitchenCatchupBoard({
    activity: pausedByOtherActivity,
    inbox,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  const pausedOtherCard = pausedByOtherModel.cards.find((c) => c.root === hex(85));
  assert.equal(pausedOtherCard?.bucket, "ready_to_check");
  assert.match(pausedOtherCard?.statusLine ?? "", /Paused by Graham/);
  assert.notEqual(
    pausedOtherCard?.watermarkId,
    pausedCard?.watermarkId,
    "watermarkId reflects paused.pubkey from wire contract",
  );

  // Wire contract `inboxItem.latest_event_id` (no `.id`): two same-second non-owner mentions
  // with distinct `latest_event_id` produce distinct watermarks!
  const baseThread = { root: hex(91), lastAt: NOW_SECS - 120 };
  const mentionWm1 = observeThreadWatermark(baseThread, {
    type: "thread",
    channel: opsChannel,
    root_id: hex(91),
    latest_event_id: hex(711),
    latest_event_time: NOW_SECS - 30,
    preview: "First mention",
    unread: true,
  });
  const mentionWm2 = observeThreadWatermark(baseThread, {
    type: "thread",
    channel: opsChannel,
    root_id: hex(91),
    latest_event_id: hex(712),
    latest_event_time: NOW_SECS - 30,
    preview: "Second mention in same second",
    unread: true,
  });
  assert.equal(mentionWm1.activityMs, mentionWm2.activityMs);
  assert.notEqual(mentionWm1.watermarkId, mentionWm2.watermarkId);

  // Bidi/format override characters (`\p{Cf}`) and C1 controls are stripped in `cleanReceiptText`.
  assert.equal(
    cleanReceiptText("Approve\u202e\u2066 spoofed\u2069\u200e\u0085 deploy"),
    "Approve spoofed deploy",
  );

  // Resuming the same thread with the same working summary returns it to in_progress.
  const resumedActivity = structuredClone(activity);
  resumedActivity.channels[0].threads[4].paused = null;
  const resumedModel = buildGhostKitchenCatchupBoard({
    activity: resumedActivity,
    inbox,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  assert.equal(resumedModel.cards.find((c) => c.root === hex(85))?.bucket, "in_progress");

  // Truncated channel unread owner mention routes to Mentions (`routeToInbox: true`, `openable: false`)
  // so unverified roots never call thread.open directly.
  const truncatedMention = model.cards.find((c) => c.root === hex(86));
  assert.equal(truncatedMention?.bucket, "needs_you");
  assert.equal(truncatedMention?.canCheck, false);
  assert.equal(truncatedMention?.openable, false);
  assert.equal(truncatedMention?.routeToInbox, true);
  assert.match(truncatedMention?.statusLine ?? "", /Mentioned you/);

  // Two identically named agents ("Scout") with different pubkeys stay separate persona lanes!
  const personaLanes = groupCatchupCards(model.cards, "actor");
  const scoutLanes = personaLanes.filter((l) => l.label.startsWith("Scout"));
  assert.equal(scoutLanes.length, 2);
  assert.notEqual(scoutLanes[0].key, scoutLanes[1].key);

  // Sidebar omits `check` count before catchup state loads (`readyKnown: false`).
  assert.equal(boardSidebarLabel(model.counts, { readyKnown: false }), "Board · 1 needs you");
  assert.equal(boardSidebarLabel(model.counts, { readyKnown: true }), "Board · 1 needs you · 3 check");

  // Linked-binding normalization: case-variant duplicate roots (containing hex letters `dead`) & conflicting canPost rows are dropped.
  const letterRoot = hex(0xdead);
  assert.notEqual(letterRoot.toLowerCase(), letterRoot.toUpperCase());
  const caseDupBindings = [
    { viewer, epoch: "ep-9", channel: opsChannel, root: letterRoot.toLowerCase(), runId: "aaaa1111-1111-4111-8111-111111111111", state: "running" },
    { viewer, epoch: "ep-9", channel: opsChannel, root: letterRoot.toUpperCase(), runId: "bbbb2222-2222-4222-8222-222222222222", state: "running" },
  ];
  assert.equal(indexVerifiedLinkedBindings(caseDupBindings, activity, NOW_SECS).size, 0);

  const conflictedActivity = structuredClone(activity);
  conflictedActivity.channels.push({ channel: opsChannel, name: "ops-dup", canPost: false, threads: [] });
  assert.equal(
    indexVerifiedLinkedBindings([caseDupBindings[0]], conflictedActivity, NOW_SECS).size,
    0,
  );
});

test("summarize() lastAtRevision resurfaces a 4th same-second reply below max ID despite recentReplies=3 cap, and ignores expired history", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "gk-catchup-rev-"));
  const stateFile = path.join(dir, "state.json");
  try {
    const rootId = hex(0xbeef);
    const sameSec = NOW_SECS - 45;
    const yesterdayRoot = {
      id: rootId,
      kind: 9,
      pubkey: viewer,
      created_at: sameSec - 90_000,
      content: "Automated deploy pipeline thread",
      tags: [["h", opsChannel]],
    };
    const mkReply = (id, text) => ({
      id,
      kind: 9,
      pubkey: otherViewer,
      created_at: sameSec,
      content: text,
      tags: [["h", opsChannel], ["e", rootId, "", "root"], ["e", rootId, "", "reply"]],
    });

    const r2 = mkReply(hex(602), "Automated reply 2");
    const r3 = mkReply(hex(603), "Automated reply 3");
    const r4 = mkReply(hex(604), "Automated reply 4 (highest ID)");
    const r1Lower = mkReply(hex(601), "4th arrival with ID BELOW max ID");

    // 1. Summarize root + 3 same-second replies -> recentReplies capped at 3, max ID = hex(604).
    const sum3WithRoot = summarize([yesterdayRoot, r2, r3, r4], () => "Bot");
    assert.equal(sum3WithRoot.threads.length, 1);
    const t3 = sum3WithRoot.threads[0];
    assert.equal(t3.recentReplies.length, 3);
    assert.equal(t3.recentReplies[0].id, hex(604));
    assert.ok(t3.lastAtRevision, "summarize emits lastAtRevision");

    let liveAct = {
      status: "live",
      marker: { epoch: "ep-rev", sequence: 1 },
      refreshedAt: NOW,
      error: null,
      viewer,
      channels: [{ channel: opsChannel, name: "ops", canPost: true, threads: [t3] }],
    };
    const store = createCatchupStore({
      owner: viewer,
      currentActivity: () => liveAct,
      stateFile,
      env: {},
      now: () => NOW,
    });

    // Viewer checks the thread with 3 same-second replies -> Done today.
    const checked = await store.check({ channel: opsChannel, root: rootId, checkedAtMs: sameSec * 1000 });
    const persisted = await store.state();
    assert.equal(checked.checkedAtMs, sameSec * 1000);
    assert.equal(
      buildGhostKitchenCatchupBoard({ activity: liveAct, catchupState: persisted, nowMs: NOW, localDayStartMs: DAY_START }).cards[0]?.bucket,
      "done_today",
    );

    // 2. Yesterday's root expires from the 24h window (only r2, r3, r4 remain; root resolved via workspaceKnown:true):
    //    `lastAtRevision` is IDENTICAL, so the checked thread stays in Done today!
    const sum3Expired = summarize([r2, r3, r4], () => "Bot");
    const t3Expired = { ...sum3Expired.threads[0], workspaceKnown: true, rootPreview: "Automated deploy pipeline thread" };
    assert.equal(t3Expired.lastAtRevision, t3.lastAtRevision);
    const expiredAct = {
      ...liveAct,
      channels: [{ channel: opsChannel, name: "ops", canPost: true, threads: [t3Expired] }],
    };
    assert.equal(
      buildGhostKitchenCatchupBoard({ activity: expiredAct, catchupState: persisted, nowMs: NOW, localDayStartMs: DAY_START }).cards[0]?.bucket,
      "done_today",
    );

    // 3. A 4th reply arrives at the EXACT same second with ID hex(601) < hex(602) < hex(603) < hex(604):
    //    recentReplies STILL has length 3 with identical max ID hex(604), yet lastAtRevision changes -> RESURFACES!
    const sum4 = summarize([yesterdayRoot, r2, r3, r4, r1Lower], () => "Bot");
    const t4 = sum4.threads[0];
    assert.equal(t4.recentReplies.length, 3);
    assert.equal(t4.recentReplies[0].id, hex(604), "max ID in recentReplies is unchanged");
    assert.notEqual(t4.lastAtRevision, t3.lastAtRevision, "untruncated lastAtRevision changes on 4th same-second reply");

    const act4 = {
      ...liveAct,
      channels: [{ channel: opsChannel, name: "ops", canPost: true, threads: [t4] }],
    };
    const board4 = buildGhostKitchenCatchupBoard({ activity: act4, catchupState: persisted, nowMs: NOW, localDayStartMs: DAY_START });
    assert.equal(board4.cards[0]?.bucket, "ready_to_check");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
