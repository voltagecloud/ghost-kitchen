import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import {
  CATCHUP_BUCKETS,
  EXPEDITER_SCOPE_LINE,
  MAX_BLOCKS_PER_CARD,
  MAX_SHOW_ROWS_PER_BLOCK,
  MAX_SOURCE_EXCERPT_LEN,
  MAX_WATERMARK_SEGMENT_LEN,
  THREAD_DRIVE_STATES,
  blockWatermarkSegment,
  boardSidebarLabel,
  buildGhostKitchenCatchupBoard,
  cleanReceiptText,
  deriveThreadDriveState,
  groupCatchupCards,
  hasBlockingBlock,
  indexVerifiedLinkedBindings,
  observeThreadWatermark,
  resolveAskBlockActionTarget,
  resolveBlockActionOwnership,
  resolveUnstickBlockActionTarget,
  sanitizeCatchupBlocks,
  sanitizeCatchupSourceContext,
  sanitizeExternalUrl,
  scopedThreadCheckKey,
  scrubCatchupText,
} from "./channels/shared/catchup-board.mjs";
import { isOrderUpExpediterText, isOrderUpWorkerText } from "./channels/shared/threads.mjs";
import { summarize } from "./channels/server/activity.mjs";
import {
  MAX_RESPONSE_BYTES,
  MAX_STORE_ENTRIES,
  RETENTION_MS,
  createCatchupStore,
  parseOrderUpExpediterSummary,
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
  assert.equal(model.counts.ready_to_check, 0);
  assert.equal(model.counts.done_today, 2);
  assert.equal(boardSidebarLabel(model.counts), "Channels · 2 needs you · 1 working");

  // Persona swim-lane grouping exposes Forger and Pointman lanes cleanly.
  const byPersona = groupCatchupCards(model.cards, "actor");
  assert.ok(byPersona.some((l) => l.label === "Forger"));
  assert.ok(byPersona.some((l) => l.label === "Pointman"));

  // A newer informational reply stays in Done today.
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
  assert.equal(resurfaced.counts.ready_to_check, 0);
  assert.equal(resurfaced.counts.done_today, 3);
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
  assert.equal(guestCard?.bucket, "done_today");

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
    // sharing the first 32 characters (`hex(501)` vs `hex(502)`) must update the receipt.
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
    assert.equal(resurfacedCard?.bucket, "done_today");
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
  assert.equal(multiCard?.bucket, "done_today");
  assert.equal(multiCard?.receipt, "Newer correction from Beta: tier 2 cap is $500");
  assert.equal(multiCard?.actor?.name, "Beta");

  // Newest reply wins over older agent summary & older reply in newest-first recentReplies.
  const slideCard = model.cards.find((c) => c.root === hex(84));
  assert.equal(slideCard?.bucket, "done_today");
  assert.equal(slideCard?.receipt, "Found discrepancy on slide 4");

  // Paused thread with fresh working summary is NOT in_progress; derives "you" from `paused.pubkey === viewer`
  // and falls back to `paused.name` when paused by another human (wire contract `{ pubkey, name }`).
  const pausedCard = model.cards.find((c) => c.root === hex(85));
  assert.equal(pausedCard?.bucket, "done_today");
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
  assert.equal(pausedOtherCard?.bucket, "done_today");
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
  assert.equal(boardSidebarLabel(model.counts, { readyKnown: false }), "Channels · 1 needs you");
  assert.equal(boardSidebarLabel(model.counts, { readyKnown: true }), "Channels · 1 needs you");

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

test("summarize() lastAtRevision detects a 4th same-second reply below max ID despite recentReplies=3 cap, and ignores expired history", async () => {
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
    assert.equal(board4.cards[0]?.bucket, "done_today");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("LAB-487 sanitizers: scrub secrets/host paths/64-hex pubkeys, cap blocks/rows, enforce max 1 ask, and compute pure action ownership", () => {
  // Secret, base64 Bearer, CLI-flag/quoted/unterminated/JSON credentials, assignment-prefixed host paths, bidi/control, and long hex redaction.
  const scrubbed = scrubCatchupText(
    'Bearer abcdef123456== ghp_1234567890abcdef --token=cliFlagSecret token=supersecret password="quotedSecret" {"api_key": "jsonSecret"} cwd=/home/alice/project /Users/alice/.ssh/id_ed25519 C:\\Users\\bob\\tok \u202e ' +
      hex(0x99),
  );
  assert.doesNotMatch(
    scrubbed,
    /abcdef123456|ghp_1234|cliFlagSecret|supersecret|quotedSecret|jsonSecret|\/home\/alice|\/Users\/alice|C:\\Users|\u202e/,
  );
  assert.doesNotMatch(scrubbed, new RegExp(hex(0x99)));
  assert.match(scrubbed, /Bearer \[redacted\]/);
  assert.match(scrubbed, /--token=\[redacted\]/);
  assert.match(scrubbed, /cwd=\[path\]/);
  assert.match(scrubbed, /\[path\]/);
  const truncatedQuoteScrub = scrubCatchupText('Error: password="truncatedSecretValue…');
  assert.doesNotMatch(truncatedQuoteScrub, /truncatedSecretValue/);
  assert.match(truncatedQuoteScrub, /password=\[redacted\]/);
  const multilineQuoteScrub = scrubCatchupText('Error: password="multilineSecret\nNext safe line');
  assert.doesNotMatch(multilineQuoteScrub, /multilineSecret/);
  assert.match(multilineQuoteScrub, /password=\[redacted\]\nNext safe line/);

  // Source context rejects raw 64-hex pubkeys in author, unsafe/loopback URLs, and invalid kinds; scrubs author + excerpt.
  const longExcerpt = `${"word ".repeat(80)}sk-ant-1234567890abcdefgh cwd=/tmp/leak.txt {"secret": "leak99"}`;
  const src = sanitizeCatchupSourceContext({
    kind: "thread",
    label: "#ops reply",
    author: hex(0x42),
    timestamp: "3m ago",
    excerpt: longExcerpt,
    url: "javascript:alert(1)",
  });
  assert.ok(src);
  assert.equal(src.author, null, "raw 64-hex pubkey in author must be omitted");
  assert.equal(src.url, null, "non-http URL must be dropped");
  assert.ok(src.excerpt.length <= MAX_SOURCE_EXCERPT_LEN);
  assert.doesNotMatch(src.excerpt, /sk-ant-|\/tmp\/leak|leak99/);
  const scrubbedAuthorSrc = sanitizeCatchupSourceContext({
    kind: "thread",
    label: "#ops",
    author: 'Alice password="bad" cwd=/home/alice/x',
    excerpt: "ok",
    url: "http://127.0.0.1:8741/internal",
  });
  assert.doesNotMatch(scrubbedAuthorSrc?.author ?? "", /bad|\/home\/alice/);
  assert.equal(scrubbedAuthorSrc?.url, null, "loopback source URL must be rejected");
  assert.equal(
    sanitizeCatchupSourceContext({
      kind: "thread",
      label: "#ops",
      excerpt: "ok",
      url: "http://localhost:3000/test",
    })?.url,
    null,
    "localhost source URL must be rejected",
  );
  assert.equal(
    sanitizeCatchupBlocks([
      {
        id: "u-loop",
        revision: 1,
        type: "unstick",
        kind: "access",
        prompt: 'Unlock cwd=/var/run/sock {"token":"secretval"}',
        actionLabel: "Open",
        url: "http://[::1]:8080/auth",
      },
    ])[0]?.url,
    null,
    "loopback unstick URL must be rejected",
  );
  assert.doesNotMatch(
    sanitizeCatchupBlocks([
      {
        id: "u-loop",
        revision: 1,
        type: "unstick",
        kind: "access",
        prompt: 'Unlock cwd=/var/run/sock {"token":"secretval"}',
        actionLabel: "Open",
        url: null,
      },
    ])[0]?.prompt ?? "",
    /\/var\/run|secretval/,
  );
  assert.equal(sanitizeCatchupSourceContext({ kind: "bogus", label: "x", excerpt: "y" }), null);
  assert.equal(
    sanitizeCatchupSourceContext({
      kind: "thread",
      label: "#ops",
      excerpt: "ok",
      url: "https://user:pass@example.com/a",
    })?.url,
    null,
  );

  // Blocks cap at MAX_BLOCKS_PER_CARD (4), max 1 ask, MAX_SHOW_ROWS_PER_BLOCK (4), dedup id, normalize revision >= 1.
  const blocks = sanitizeCatchupBlocks([
    {
      id: "evidence",
      revision: 0,
      type: "show",
      variant: "evidence",
      title: "Checks /var/log/secret",
      rows: [
        { label: "R1", value: "token=abc123", tone: "warning" },
        { label: "R2", value: "v2" },
        { label: "R3", value: "v3" },
        { label: "R4", value: "v4" },
        { label: "R5-dropped", value: "v5" },
      ],
    },
    { id: "evidence", revision: 9, type: "show", variant: "note", rows: [{ label: "Dup", value: "x" }] },
    { id: "ask-1", revision: 2, type: "ask", prompt: "First ask", actionLabel: "Open thread", actionKind: "decide" },
    { id: "ask-2", revision: 1, type: "ask", prompt: "Second ask dropped", actionLabel: "Open thread", actionKind: "open" },
    { id: "unstick-1", revision: 1, type: "unstick", kind: "access", prompt: "Needs access", actionLabel: "Open thread", url: "https://example.com/help" },
    { id: "unstick-2", revision: 1, type: "unstick", kind: "decision", prompt: "Third block", actionLabel: "Open thread", url: null },
    { id: "show-5-dropped", revision: 1, type: "show", variant: "note", rows: [{ label: "Overflow", value: "x" }] },
  ]);
  assert.equal(blocks.length, MAX_BLOCKS_PER_CARD);
  assert.deepEqual(blocks.map((b) => b.id), ["evidence", "ask-1", "unstick-1", "unstick-2"]);
  assert.equal(blocks[0].revision, 1, "revision < 1 clamps to 1");
  assert.equal(blocks[0].rows.length, MAX_SHOW_ROWS_PER_BLOCK);
  assert.doesNotMatch(blocks[0].title ?? "", /\/var\/log/);
  assert.doesNotMatch(blocks[0].rows[0].value, /abc123/);
  assert.equal(blocks.filter((b) => b.type === "ask").length, 1, "strictly at most one ask block");
  assert.equal(hasBlockingBlock(blocks), true);
  assert.equal(hasBlockingBlock([blocks[0]]), false);

  // Action target resolution: unsupported mutation kinds return null; ownership matches rendered actions.
  const capsThread = { canOpenThread: true, canOpenInbox: false, canOpenUrl: true };
  for (const unsupported of ["approve_pass", "retry", "publish", "queue"]) {
    assert.equal(
      resolveAskBlockActionTarget({ id: "a", revision: 1, type: "ask", prompt: "p", actionLabel: "Act", actionKind: unsupported }, capsThread),
      null,
      `ask actionKind=${unsupported} must not fall back to open_thread`,
    );
  }
  assert.equal(resolveAskBlockActionTarget(blocks[1], capsThread), "open_thread");
  assert.equal(resolveAskBlockActionTarget(blocks[1], { canOpenThread: false, canOpenInbox: true, canOpenUrl: true }), "open_inbox");
  assert.equal(resolveUnstickBlockActionTarget(blocks[2], capsThread), "open_url");
  assert.equal(resolveUnstickBlockActionTarget(blocks[2], { canOpenThread: true, canOpenInbox: false, canOpenUrl: false }), "open_thread");
  assert.deepEqual(resolveBlockActionOwnership([blocks[2]], capsThread), {
    handlesOpenThread: false,
    handlesOpenInbox: false,
  });
  assert.deepEqual(resolveBlockActionOwnership([blocks[1], blocks[2]], capsThread), {
    handlesOpenThread: true,
    handlesOpenInbox: false,
  });
});

test("LAB-487 event-matched sourceOfTruth, authorization/revocation suppression, absent-block parity, and two-component watermark contract", () => {
  const mayaKey = hex(0x501);
  const unknownKey = hex(0x502);
  const rootMention = hex(0x601);
  const rootReply = hex(0x602);
  const rootRootOnly = hex(0x603);
  const rootReady = hex(0x604);
  const rootGuest = hex(0x605);
  const rootUnknownPerm = hex(0x606);
  const rootConflicted = hex(0x607);
  const rootBlocked = hex(0x608);
  const rootPaused = hex(0x609);
  const rootUnmatched = hex(0x60a);
  const unknownPermChannel = "44444444-4444-4444-8444-444444444444";
  const conflictChannel = "55555555-5555-4555-8555-555555555555";

  const makeActivity = ({ status = "live", refreshedAt = NOW } = {}) => ({
    status,
    marker: { epoch, sequence: 10 },
    refreshedAt,
    error: null,
    viewer,
    channels: [
      {
        directory: "ops",
        path: "/workspaces/ops",
        channel: opsChannel,
        name: "ops",
        canPost: true,
        people: ["You", "Maya"],
        threads: [
          // 1. Unread owner_mention with unknown author pubkey -> ties excerpt/author/time to mention, author=null (no 64-hex leak).
          {
            root: rootMention,
            messages: 3,
            people: ["You", "Maya"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 30,
            lastAuthor: "Maya",
            lastPreview: "Later reply from Maya",
            rootPreview: "Vendor rollout plan",
            recentReplies: [
              { id: hex(0x701), at: NOW_SECS - 30, author: { pubkey: mayaKey, name: "Maya" }, preview: "Later reply from Maya" },
            ],
            agents: [],
          },
          // 2. No unread mention -> uses newest recentReplies event (author + timestamp tied to reply, NOT starter/lastAt).
          {
            root: rootReply,
            messages: 2,
            people: ["You", "Maya"],
            starter: { pubkey: viewer, name: "You" },
            startedAt: NOW_SECS - 7200,
            participants: [{ pubkey: viewer, name: "You" }, { pubkey: mayaKey, name: "Maya" }],
            openable: true,
            lastAt: NOW_SECS - 120,
            lastAuthor: "Maya",
            lastPreview: "Fallback last preview",
            rootPreview: "Budget approval",
            recentReplies: [
              { id: hex(0x702), at: NOW_SECS - 180, author: { pubkey: mayaKey, name: "Maya" }, preview: "Approve Option B? Bearer secretToken12345" },
            ],
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "needs-you", reason: "", source: "summary", at: NOW_SECS - 180, text: "Need decision on Option B" },
            ],
          },
          // 3. No recentReplies and empty lastPreview -> falls back to rootPreview + starter + startedAt (never substitutes lastAt).
          {
            root: rootRootOnly,
            messages: 1,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            startedAt: NOW_SECS - 3600,
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 60,
            lastAuthor: "You",
            lastPreview: "",
            rootPreview: "Root question needing approval",
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "needs-you", reason: "", source: "summary", at: NOW_SECS - 60, text: "https://only-a-link.example/" },
            ],
          },
          // 4. Non-needs_you (done_today) -> absent-block parity (`sourceOfTruth: null`, `blocks: null`).
          {
            root: rootReady,
            messages: 2,
            people: ["You", "Maya"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 300,
            lastAuthor: "Maya",
            lastPreview: "Draft completed",
            rootPreview: "Quarterly memo",
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "stopped", reason: "", source: "summary", at: NOW_SECS - 300, text: "Draft completed" },
            ],
          },
          // 5. Blocked agent -> emits `show` + `unstick` (`kind: "decision"`).
          {
            root: rootBlocked,
            messages: 2,
            people: ["You", "Maya"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 90,
            lastAuthor: "Maya",
            lastPreview: "Blocked waiting for sign-off",
            rootPreview: "Release checklist",
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "blocked", reason: "Missing policy decision", source: "summary", at: NOW_SECS - 90, text: "Cannot proceed without approval" },
            ],
          },
          // 6. Paused needs-you thread -> emits `unstick` (`kind: "access"`).
          {
            root: rootPaused,
            messages: 2,
            people: ["You", "Maya"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            paused: { pubkey: viewer, name: "You" },
            lastAt: NOW_SECS - 150,
            lastAuthor: "Maya",
            lastPreview: "Paused awaiting confirmation",
            rootPreview: "Paused vendor call",
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "needs-you", reason: "", source: "summary", at: NOW_SECS - 150, text: "Waiting on confirmation" },
            ],
          },
        ],
      },
      // Guest channel (`canPost: false`) -> suppresses sourceOfTruth, emits static access unstick only (no excerpt/ask).
      {
        directory: "guest",
        path: "/workspaces/guest",
        channel: guestChannel,
        name: "guest-room",
        canPost: false,
        people: ["You", "Maya"],
        threads: [
          {
            root: rootGuest,
            messages: 2,
            people: ["You", "Maya"],
            starter: { pubkey: mayaKey, name: "Maya" },
            participants: [{ pubkey: mayaKey, name: "Maya" }],
            openable: true,
            lastAt: NOW_SECS - 120,
            lastAuthor: "Maya",
            lastPreview: "Confidential guest excerpt must not show",
            rootPreview: "Guest update",
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "needs-you", reason: "", source: "summary", at: NOW_SECS - 120, text: "Secret prompt" },
            ],
          },
        ],
      },
      // Unknown `canPost: undefined` -> suppresses both sourceOfTruth and blocks.
      {
        directory: "unknown-perm",
        path: "/workspaces/unknown-perm",
        channel: unknownPermChannel,
        name: "unknown-perm",
        people: ["You"],
        threads: [
          {
            root: rootUnknownPerm,
            messages: 1,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 100,
            lastAuthor: "You",
            lastPreview: "Unverified channel excerpt",
            rootPreview: "Unverified channel thread",
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "needs-you", reason: "", source: "summary", at: NOW_SECS - 100, text: "Wait" },
            ],
          },
        ],
      },
      // Conflicted `canPost` across duplicate channel entries -> suppresses both sourceOfTruth and blocks.
      {
        directory: "conflict-a",
        path: "/workspaces/conflict-a",
        channel: conflictChannel,
        name: "conflict",
        canPost: true,
        people: ["You"],
        threads: [
          {
            root: rootConflicted,
            messages: 1,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 80,
            lastAuthor: "You",
            lastPreview: "Conflicted excerpt",
            rootPreview: "Conflicted thread",
            agents: [
              { pubkey: mayaKey, name: "Maya", owner: { pubkey: viewer, name: "You" }, state: "needs-you", reason: "", source: "summary", at: NOW_SECS - 80, text: "Wait" },
            ],
          },
        ],
      },
      {
        directory: "conflict-b",
        path: "/workspaces/conflict-b",
        channel: conflictChannel,
        name: "conflict",
        canPost: false,
        people: ["You"],
        threads: [],
      },
    ],
  });

  const liveInbox = {
    status: "live",
    error: null,
    supported: true,
    items: [
      {
        type: "thread",
        channel: opsChannel,
        root_id: rootMention,
        latest_event_id: hex(0x801),
        latest_event_time: NOW_SECS - 30,
        mentioning_author: unknownKey,
        mentioned_key: viewer,
        preview: "Earlier mention preview",
        unread: true,
        owner_mention: {
          event_id: hex(0x802),
          event_time: NOW_SECS - 600,
          author: unknownKey,
          preview: "@You please confirm vendor terms with token=topsecret",
          unread: true,
        },
      },
      // Unmatched older mention on writable channel -> emits event-matched sourceOfTruth + ask-mention (`Open Mentions`).
      {
        type: "thread",
        channel: opsChannel,
        root_id: rootUnmatched,
        latest_event_id: hex(0x803),
        latest_event_time: NOW_SECS - 240,
        mentioning_author: unknownKey,
        mentioned_key: viewer,
        preview: "Older thread mention",
        unread: true,
        owner_mention: {
          event_id: hex(0x804),
          event_time: NOW_SECS - 240,
          author: unknownKey,
          preview: "@You review older budget thread",
          unread: true,
        },
      },
      // Unmatched mention carrying Order Up worker marker ONLY in `owner_mention.preview` -> must be excluded!
      {
        type: "thread",
        channel: opsChannel,
        root_id: hex(0x60b),
        latest_event_id: hex(0x805),
        latest_event_time: NOW_SECS - 200,
        mentioning_author: unknownKey,
        mentioned_key: viewer,
        preview: "Innocent summary preview",
        unread: true,
        owner_mention: {
          event_id: hex(0x806),
          event_time: NOW_SECS - 200,
          author: unknownKey,
          preview: "[order-up-worker run=xyz] Internal worker ping",
          unread: true,
        },
      },
      // Unmatched mention on guest channel -> suppresses title/receipt/sourceOfTruth, emits static access unstick only.
      {
        type: "thread",
        channel: guestChannel,
        root_id: hex(0x60c),
        latest_event_id: hex(0x807),
        latest_event_time: NOW_SECS - 190,
        mentioning_author: unknownKey,
        mentioned_key: viewer,
        preview: "Confidential guest mention title",
        unread: true,
        owner_mention: {
          event_id: hex(0x808),
          event_time: NOW_SECS - 190,
          author: unknownKey,
          preview: "Confidential guest mention body",
          unread: true,
        },
      },
    ],
  };

  const liveBoard = buildGhostKitchenCatchupBoard({
    activity: makeActivity(),
    inbox: liveInbox,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });

  // 1. Mention event matched: excerpt, timestamp (10m ago, NOT 1m ago reply), author=null (unknown pubkey never leaked).
  const mentionCard = liveBoard.cards.find((c) => c.root === rootMention);
  assert.equal(mentionCard?.sourceOfTruth?.label, "#ops mention");
  assert.equal(mentionCard?.sourceOfTruth?.author, null);
  assert.equal(mentionCard?.sourceOfTruth?.timestamp, "10m ago");
  assert.match(mentionCard?.sourceOfTruth?.excerpt ?? "", /please confirm vendor terms/);
  assert.doesNotMatch(mentionCard?.sourceOfTruth?.excerpt ?? "", /topsecret/);
  assert.equal(mentionCard?.blocks?.some((b) => b.type === "ask"), true);
  assert.equal(mentionCard?.canCheck, false);

  // 2. Reply event matched: author Maya, timestamp 3m ago, secret scrubbed.
  const replyCard = liveBoard.cards.find((c) => c.root === rootReply);
  assert.equal(replyCard?.sourceOfTruth?.label, "#ops reply");
  assert.equal(replyCard?.sourceOfTruth?.author, "Maya");
  assert.equal(replyCard?.sourceOfTruth?.timestamp, "3m ago");
  assert.match(replyCard?.sourceOfTruth?.excerpt ?? "", /Bearer \[redacted\]/);
  assert.doesNotMatch(replyCard?.sourceOfTruth?.excerpt ?? "", /secretToken12345/);

  // 3. Root fallback uses starter + startedAt (1h ago, NOT lastAt 1m ago) and URL-only agent text falls back to non-empty Ask prompt.
  const rootOnlyCard = liveBoard.cards.find((c) => c.root === rootRootOnly);
  assert.equal(rootOnlyCard?.sourceOfTruth?.author, "You");
  assert.equal(rootOnlyCard?.sourceOfTruth?.timestamp, "1h ago");
  assert.equal(rootOnlyCard?.sourceOfTruth?.excerpt, "Root question needing approval");
  assert.equal(rootOnlyCard?.blocks?.find((b) => b.type === "ask")?.prompt, "Your response is needed before work can continue.");

  // 4. Absent-block parity on non-needs_you cards: sourceOfTruth=null, blocks=null, byte-identical watermark.
  const readyCard = liveBoard.cards.find((c) => c.root === rootReady);
  assert.equal(readyCard?.bucket, "done_today");
  assert.equal(readyCard?.sourceOfTruth, null);
  assert.equal(readyCard?.blocks, null);
  assert.equal(readyCard?.canCheck, false);
  const readyThread = makeActivity().channels[0].threads[3];
  const baseReadyWm = observeThreadWatermark(readyThread, null, null);
  const withEmptyBlocksWm = observeThreadWatermark(readyThread, null, null, []);
  assert.equal(readyCard?.watermarkId, baseReadyWm.watermarkId);
  assert.deepEqual(withEmptyBlocksWm, baseReadyWm);

  // 5. Blocked & paused threads emit typed `unstick` blocks.
  const blockedCard = liveBoard.cards.find((c) => c.root === rootBlocked);
  assert.equal(blockedCard?.blocks?.find((b) => b.type === "unstick")?.kind, "decision");
  const pausedCard = liveBoard.cards.find((c) => c.root === rootPaused);
  assert.equal(pausedCard?.blocks?.find((b) => b.type === "unstick")?.kind, "access");

  // 6. Guest channel suppresses sourceOfTruth, receipt, and preview-derived title; static access unstick only.
  const guestCard = liveBoard.cards.find((c) => c.root === rootGuest);
  assert.equal(guestCard?.title, "#guest-room thread");
  assert.equal(guestCard?.receipt, null);
  assert.equal(guestCard?.sourceOfTruth, null);
  assert.equal(guestCard?.blocks?.length, 1);
  assert.equal(guestCard?.blocks?.[0]?.type, "unstick");
  assert.equal(guestCard?.blocks?.[0]?.kind, "access");
  assert.doesNotMatch(JSON.stringify(guestCard), /Confidential|Secret prompt|Guest update/);

  // 7. Unknown/conflicted canPost suppress title previews, receipt, sourceOfTruth, and blocks.
  const unknownPermCard = liveBoard.cards.find((c) => c.root === rootUnknownPerm);
  const conflictedCard = liveBoard.cards.find((c) => c.root === rootConflicted);
  assert.equal(unknownPermCard?.title, "#unknown-perm thread");
  assert.equal(unknownPermCard?.receipt, null);
  assert.equal(unknownPermCard?.sourceOfTruth, null);
  assert.equal(unknownPermCard?.blocks, null);
  assert.equal(conflictedCard?.title, "#conflict thread");
  assert.equal(conflictedCard?.receipt, null);
  assert.equal(conflictedCard?.sourceOfTruth, null);
  assert.equal(conflictedCard?.blocks, null);
  assert.doesNotMatch(JSON.stringify(unknownPermCard), /Unverified channel/);
  assert.doesNotMatch(JSON.stringify(conflictedCard), /Conflicted excerpt|Conflicted thread/);

  // 8. Unmatched writable mention card emits sourceOfTruth + ask-mention; worker owner_mention excluded; guest unmatched mention hides previews.
  const unmatchedCard = liveBoard.cards.find((c) => c.root === rootUnmatched);
  assert.equal(unmatchedCard?.routeToInbox, true);
  assert.equal(unmatchedCard?.sourceOfTruth?.excerpt, "@You review older budget thread");
  assert.equal(unmatchedCard?.sourceOfTruth?.author, null);
  assert.equal(unmatchedCard?.blocks?.[0]?.type, "ask");
  assert.equal(unmatchedCard?.blocks?.[0]?.actionLabel, "Open Mentions");
  assert.equal(liveBoard.cards.find((c) => c.root === hex(0x60b)), undefined, "worker marker in owner_mention.preview must be excluded");
  const guestMentionCard = liveBoard.cards.find((c) => c.root === hex(0x60c));
  assert.equal(guestMentionCard?.title, "#guest-room mention");
  assert.equal(guestMentionCard?.receipt, null);
  assert.equal(guestMentionCard?.sourceOfTruth, null);
  assert.equal(guestMentionCard?.blocks?.[0]?.type, "unstick");
  assert.doesNotMatch(JSON.stringify(guestMentionCard), /Confidential guest mention/);

  // 9. Stale activity or stale/errored inbox suppresses unauthorized excerpts/blocks/receipts/titles cleanly.
  const staleBoard = buildGhostKitchenCatchupBoard({
    activity: makeActivity({ status: "stale" }),
    inbox: liveInbox,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  for (const card of staleBoard.cards) {
    assert.equal(card.sourceOfTruth, null, `stale feed must omit sourceOfTruth on ${card.root}`);
    assert.equal(card.blocks, null, `stale feed must omit blocks on ${card.root}`);
    assert.equal(card.receipt, null, `stale feed must omit receipt on ${card.root}`);
  }
  const staleInboxBoard = buildGhostKitchenCatchupBoard({
    activity: makeActivity(),
    inbox: { ...liveInbox, status: "stale", error: "relay disconnected" },
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  // Mention-only thread must NOT enter needs_you or generate ask-respond when inbox is stale!
  const staleMentionCard = staleInboxBoard.cards.find((c) => c.root === rootMention);
  assert.equal(staleMentionCard?.bucket, "done_today", "stale inbox mention must not promote thread to needs_you");
  assert.equal(staleMentionCard?.sourceOfTruth, null);
  assert.equal(staleMentionCard?.blocks, null);
  // Independently live activity decision (`rootReply`) still stays needs_you with live blocks.
  const liveDecisionUnderStaleInbox = staleInboxBoard.cards.find((c) => c.root === rootReply);
  assert.equal(liveDecisionUnderStaleInbox?.bucket, "needs_you");
  assert.equal(liveDecisionUnderStaleInbox?.sourceOfTruth?.label, "#ops reply");
  assert.equal(staleInboxBoard.cards.find((c) => c.root === rootUnmatched), undefined, "stale inbox must not synthesize unmatched mention cards");

  // 10. Two-component watermark contract with block revisions + linked suffix + compaction <= 131 chars.
  const crowdedThread = {
    ...readyThread,
    lastAt: NOW_SECS - 45,
    lastAtRevision: "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6",
    agents: Array.from({ length: 8 }, (_, idx) => ({
      pubkey: hex(0x900 + idx),
      name: `Agent${idx}`,
      owner: { pubkey: viewer, name: "You" },
      state: "stopped",
      reason: "",
      source: "summary",
      at: NOW_SECS - 45,
      text: `Done ${idx}`,
    })),
  };
  const linked = {
    viewer,
    epoch,
    channel: opsChannel,
    root: rootReady,
    runId: runA,
    state: "waiting",
    updatedAt: new Date((NOW_SECS - 10) * 1000).toISOString(),
  };
  const rev1Blocks = sanitizeCatchupBlocks([
    { id: "evidence", revision: 1, type: "show", variant: "evidence", rows: [{ label: "A", value: "1" }] },
    { id: "ask-respond", revision: 1, type: "ask", prompt: "Decide", actionLabel: "Open thread", actionKind: "decide" },
  ]);
  const rev2Blocks = sanitizeCatchupBlocks([
    { id: "evidence", revision: 1, type: "show", variant: "evidence", rows: [{ label: "A", value: "1" }] },
    { id: "ask-respond", revision: 2, type: "ask", prompt: "Decide v2", actionLabel: "Open thread", actionKind: "decide" },
  ]);
  assert.ok((blockWatermarkSegment(rev1Blocks) ?? "").length <= MAX_WATERMARK_SEGMENT_LEN);
  const wm1 = observeThreadWatermark(crowdedThread, null, linked, rev1Blocks);
  const wm2 = observeThreadWatermark(crowdedThread, null, linked, rev2Blocks);
  assert.equal(wm1.activityMs, (NOW_SECS - 45) * 1000, "activityMs stays daemon-observable");
  assert.ok(wm1.watermarkId.length <= 131 && wm2.watermarkId.length <= 131, `expected <= 131 chars, got ${wm1.watermarkId.length}`);
  assert.match(wm1.watermarkId, /\|u:[0-9a-f]{16}:\d+$/, "linked suffix preserved after compaction");
  assert.match(wm2.watermarkId, /\|u:[0-9a-f]{16}:\d+$/, "linked suffix preserved after compaction");
  assert.notEqual(wm1.watermarkId, wm2.watermarkId, "same-second block revision bump changes watermarkId");
  assert.equal(wm1.watermarkId.split("|u:")[1], wm2.watermarkId.split("|u:")[1], "linked component stays independent");
});

test("LAB-487 missing/malformed viewer fail-closed: suppresses matched/unmatched mentions, previews, receipts, source, prompts, and actions even when canPost:true", () => {
  const mayaKey = hex(0x511);
  const rootMatched = hex(0x611);
  const rootUnmatched = hex(0x612);
  const rootLegacyReady = hex(0x613);

  const buildActivityWithViewer = (
    viewerValue,
    { includeViewerProp = true, includeCanPost = true, canPost = true } = {},
  ) => {
    const channelObj = {
      directory: "ops",
      path: "/workspaces/ops",
      channel: opsChannel,
      name: "ops",
      people: ["You", "Maya"],
      threads: [
        {
          root: rootMatched,
          messages: 2,
          people: ["You", "Maya"],
          starter: { pubkey: mayaKey, name: "Maya" },
          participants: [{ pubkey: mayaKey, name: "Maya" }],
          openable: true,
          lastAt: NOW_SECS - 45,
          lastAuthor: "Maya",
          lastPreview: "Sensitive matched thread preview",
          rootPreview: "Sensitive matched thread title",
          recentReplies: [
            { id: hex(0x711), at: NOW_SECS - 45, author: { pubkey: mayaKey, name: "Maya" }, preview: "Sensitive matched reply" },
          ],
          agents: [
            {
              pubkey: mayaKey,
              name: "Maya",
              owner: { pubkey: viewer, name: "You" },
              state: "needs-you",
              reason: "",
              source: "summary",
              at: NOW_SECS - 45,
              text: "Sensitive agent decision prompt",
            },
          ],
        },
        {
          root: rootLegacyReady,
          messages: 1,
          people: ["You", "Maya"],
          starter: { pubkey: mayaKey, name: "Maya" },
          participants: [{ pubkey: mayaKey, name: "Maya" }],
          openable: true,
          lastAt: NOW_SECS - 90,
          lastAuthor: "Maya",
          lastPreview: "Legacy ready receipt preserved for verified viewer",
          rootPreview: "Legacy ready title",
          agents: [],
        },
      ],
    };
    if (includeCanPost) channelObj.canPost = canPost;
    const base = {
      status: "live",
      marker: { epoch, sequence: 20 },
      refreshedAt: NOW,
      error: null,
      channels: [channelObj],
    };
    if (includeViewerProp) base.viewer = viewerValue;
    return base;
  };

  const liveInbox = {
    status: "live",
    error: null,
    supported: true,
    items: [
      {
        type: "thread",
        channel: opsChannel,
        root_id: rootMatched,
        latest_event_id: hex(0x811),
        latest_event_time: NOW_SECS - 30,
        mentioning_author: mayaKey,
        mentioned_key: viewer,
        preview: "Sensitive matched mention preview",
        unread: true,
        owner_mention: {
          event_id: hex(0x812),
          event_time: NOW_SECS - 30,
          author: mayaKey,
          preview: "@You approve sensitive matched transfer",
          unread: true,
        },
      },
      {
        type: "thread",
        channel: opsChannel,
        root_id: rootUnmatched,
        latest_event_id: hex(0x813),
        latest_event_time: NOW_SECS - 25,
        mentioning_author: mayaKey,
        mentioned_key: viewer,
        preview: "Sensitive unmatched mention title",
        unread: true,
        owner_mention: {
          event_id: hex(0x814),
          event_time: NOW_SECS - 25,
          author: mayaKey,
          preview: "@You approve sensitive unmatched transfer",
          unread: true,
        },
      },
    ],
  };

  // 1. Positive control: valid 64-hex viewer + canPost:true emits full authorized sourceOfTruth, blocks, and unmatched mention.
  const validBoard = buildGhostKitchenCatchupBoard({
    activity: buildActivityWithViewer(viewer),
    inbox: liveInbox,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  const validMatched = validBoard.cards.find((c) => c.root === rootMatched);
  const validUnmatched = validBoard.cards.find((c) => c.root === rootUnmatched);
  assert.equal(validMatched?.bucket, "needs_you");
  assert.equal(validMatched?.openable, true);
  assert.equal(validMatched?.sourceOfTruth?.label, "#ops mention");
  assert.match(validMatched?.sourceOfTruth?.excerpt ?? "", /approve sensitive matched transfer/);
  assert.equal(validMatched?.blocks?.some((b) => b.type === "ask"), true);
  assert.equal(validUnmatched?.bucket, "needs_you");
  assert.equal(validUnmatched?.routeToInbox, true);
  assert.match(validUnmatched?.sourceOfTruth?.excerpt ?? "", /approve sensitive unmatched transfer/);
  assert.equal(validUnmatched?.blocks?.[0]?.type, "ask");

  // 2. Legitimate non-needs_you legacy parity: verified viewer + omitted canPost preserves title/receipt with absent-block parity.
  const legacyActivity = buildActivityWithViewer(viewer, { includeCanPost: false });
  assert.equal("canPost" in legacyActivity.channels[0], false, "canPost must actually be omitted");
  const legacyParityBoard = buildGhostKitchenCatchupBoard({
    activity: legacyActivity,
    inbox: { status: "live", error: null, supported: true, items: [] },
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });
  const legacyReadyCard = legacyParityBoard.cards.find((c) => c.root === rootLegacyReady);
  assert.equal(legacyReadyCard?.bucket, "done_today");
  assert.equal(legacyReadyCard?.title, "Legacy ready title");
  assert.equal(legacyReadyCard?.receipt, "Legacy ready receipt preserved for verified viewer");
  assert.equal(legacyReadyCard?.sourceOfTruth, null);
  assert.equal(legacyReadyCard?.blocks, null);
  assert.equal(legacyReadyCard?.openable, true);
  // Needs-you card on same omitted-canPost channel still suppresses unverified context/receipt/title.
  const legacyNeedsCard = legacyParityBoard.cards.find((c) => c.root === rootMatched);
  assert.equal(legacyNeedsCard?.bucket, "needs_you");
  assert.equal(legacyNeedsCard?.title, "#ops thread");
  assert.equal(legacyNeedsCard?.receipt, null);
  assert.equal(legacyNeedsCard?.sourceOfTruth, null);
  assert.equal(legacyNeedsCard?.blocks, null);

  // 3. Negative cases: live null, omitted, malformed string, and non-string viewer with canPost:true + live unread mentions + nonempty linkedBindings.
  const sampleBindings = [
    {
      viewer,
      epoch,
      channel: opsChannel,
      root: rootMatched,
      runId: runA,
      state: "waiting",
      blocker: "Sensitive linked blocker",
      updatedAt: new Date((NOW_SECS - 15) * 1000).toISOString(),
    },
  ];
  const invalidViewerCases = [
    { label: "null viewer", activity: buildActivityWithViewer(null) },
    { label: "omitted viewer", activity: buildActivityWithViewer(undefined, { includeViewerProp: false }) },
    { label: "malformed hex viewer", activity: buildActivityWithViewer("not-a-64-hex-pubkey") },
    { label: "short hex viewer", activity: buildActivityWithViewer("deadbeef") },
    { label: "non-string object viewer", activity: buildActivityWithViewer({ toString: () => viewer }) },
  ];
  for (const { label, activity: badActivity } of invalidViewerCases) {
    assert.equal(
      indexVerifiedLinkedBindings(sampleBindings, badActivity, NOW_SECS).size,
      0,
      `${label}: indexVerifiedLinkedBindings must reject non-string/invalid viewer without throwing`,
    );
    const board = buildGhostKitchenCatchupBoard({
      activity: badActivity,
      inbox: liveInbox,
      linkedBindings: sampleBindings,
      nowMs: NOW,
      localDayStartMs: DAY_START,
    });
    assert.equal(board.counts.needs_you, 0, `${label}: must not route any card to needs_you`);
    assert.equal(
      board.cards.find((c) => c.root === rootUnmatched),
      undefined,
      `${label}: unmatched mention must be suppressed completely`,
    );
    const matched = board.cards.find((c) => c.root === rootMatched);
    assert.ok(matched, `${label}: matched thread row stays structurally tracked`);
    assert.equal(matched.bucket, "done_today");
    assert.equal(matched.title, "#ops thread", `${label}: preview-derived title must be suppressed`);
    assert.equal(matched.receipt, null, `${label}: receipt must be suppressed`);
    assert.equal(matched.sourceOfTruth, null, `${label}: sourceOfTruth must be suppressed`);
    assert.equal(matched.blocks, null, `${label}: blocks/prompts must be suppressed`);
    assert.equal(matched.canCheck, false, `${label}: check action must be suppressed`);
    assert.equal(matched.openable, false, `${label}: open-thread action must be suppressed`);
    assert.equal(matched.routeToInbox, false, `${label}: open-mentions action must be suppressed`);
    assert.doesNotMatch(
      JSON.stringify(board.cards),
      /Sensitive|approve sensitive|Legacy ready/,
      `${label}: zero sensitive previews/receipts/prompts may appear in any card`,
    );
  }
});

test("only a verified pending PR review adds attention and a check action", () => {
  assert.deepEqual(CATCHUP_BUCKETS, ["needs_you", "in_progress", "ready_to_check", "done_today"]);
  const root = hex(90);
  const thread = {
    root, openable: true, lastAt: NOW_SECS - 30, messages: 2,
    starter: { pubkey: otherViewer, name: "Other" }, participants: [],
    rootPreview: "Order Up status", lastPreview: "Review PR #123", agents: [],
  };
  const activity = {
    viewer, status: "live", marker: { epoch, sequence: 1 }, refreshedAt: NOW,
    channels: [{ channel: opsChannel, name: "ops", canPost: true, threads: [thread] }],
  };
  const review = { state: "open", merged: false, action: "review", assignee: viewer, head: "a", requestId: "1" };
  const binding = {
    viewer, epoch, channel: opsChannel, root, runId: runA, state: "succeeded",
    prUrl: "https://github.com/example/app/pull/123", review,
  };
  const build = (link, catchupState) => buildGhostKitchenCatchupBoard({
    activity, nowMs: NOW, localDayStartMs: DAY_START, linkedBindings: link ? [link] : [], catchupState,
    inbox: { status: "live", items: [{ channel: opsChannel, root_id: root, unread: true,
      latest_event_time: thread.lastAt, preview: "FYI" }] },
  });
  for (const [link, expectedDriveState] of [
    [null, "done"],
    [{ ...binding, review: undefined }, "done"],
    [{ ...binding, prUrl: null }, "done"],
    [{ ...binding, review: { ...review, merged: true } }, "done"],
    [{ ...binding, review: { ...review, merged: undefined } }, "done"],
    [{ ...binding, review: { ...review, state: "closed" } }, "done"],
    [{ ...binding, review: { ...review, state: "closed" }, prOpenUnmerged: true }, "done"],
    [{ ...binding, review: { ...review, state: null } }, "done"],
    [{ ...binding, review: null, prOpenUnmerged: true }, "waiting_external"],
    [{ ...binding, review: { ...review, assignee: otherViewer } }, "waiting_external"],
    [{ ...binding, review: { ...review, requestId: "" } }, "waiting_external"],
  ]) {
    const board = build(link);
    assert.equal(board.cards[0].bucket, "done_today");
    assert.equal(board.cards[0].driveState, expectedDriveState);
    assert.equal(board.driveCounts[expectedDriveState], 1);
    assert.equal(
      board.driveCounts.waiting_external,
      expectedDriveState === "waiting_external" ? 1 : 0,
    );
    assert.equal(board.cards[0].canCheck, false);
    assert.doesNotMatch(board.cards[0].statusLine, /Checked/);
    assert.equal(board.attentionCount, 0);
    assert.equal(boardSidebarLabel(board.counts), "Channels");
  }
  thread.agents = [{ name: "Other agent", pubkey: sam, owner: { pubkey: otherViewer },
    state: "stopped", source: "summary", at: thread.lastAt, text: "Complete" }];
  assert.equal(build(null).cards[0].canCheck, false);
  assert.equal(build(null).cards[0].bucket, "done_today");
  thread.starter = { pubkey: viewer };
  assert.equal(build(binding, {}).cards[0].bucket, "ready_to_check");
  assert.equal(build(null, {}).cards[0].newResult, null);
  const unavailable = buildGhostKitchenCatchupBoard({
    activity, nowMs: NOW, localDayStartMs: DAY_START, linkedBindings: null,
    inbox: { status: "live", items: [] },
  });
  assert.equal(unavailable.cards[0].newResult, null);
  assert.equal(build(binding, {}).cards[0].bucket, "ready_to_check");
  thread.starter = { pubkey: otherViewer };
  thread.agents = [];
  const board = build(binding);
  const card = board.cards[0];
  assert.equal(card.bucket, "ready_to_check");
  assert.equal(card.statusLine, "Review PR #123");
  assert.equal(card.canCheck, true);
  assert.equal(board.attentionCount, 1);
  assert.equal(boardSidebarLabel(board.counts), "Channels · 1 ready");
  assert.equal(
    boardSidebarLabel({ needs_you: 1, in_progress: 2, ready_to_check: 3, done_today: 4 }),
    "Channels · 1 needs you · 2 working · 3 ready",
  );
  assert.equal(
    boardSidebarLabel({ needs_you: 1, in_progress: 2, ready_to_check: 3, done_today: 4 }, { readyKnown: false }),
    "Channels · 1 needs you · 2 working",
  );
  assert.equal(
    boardSidebarLabel({ needs_you: 0, in_progress: 2, ready_to_check: 0, done_today: 1 }),
    "Channels · 2 working",
  );
  const legacy = build(null).cards[0];
  const previous = { checked: { [card.key]: legacy.activityMs }, watermarks: { [card.key]: legacy.watermarkId } };
  assert.equal(build(binding, previous).cards[0].bucket, "ready_to_check");
  assert.equal(build(binding, { checked: previous.checked }).cards[0].bucket, "ready_to_check");
  assert.deepEqual(build(null).buckets, ["needs_you", "in_progress", "done_today"]);
  assert.deepEqual(board.buckets, CATCHUP_BUCKETS);
  const saved = { checked: { [card.key]: card.activityMs }, watermarks: { [card.key]: card.watermarkId } };
  const closedBoard = build({ ...binding, review: { ...review, state: "closed" } }, saved);
  const closed = closedBoard.cards[0];
  assert.equal(closed.checkedAtMs, null);
  assert.doesNotMatch(closed.statusLine, /Checked/);
  assert.equal(closed.driveState, "done");
  assert.deepEqual(closedBoard.driveCounts, {
    driving: 0,
    waiting_external: 0,
    needs_owner: 0,
    done: 1,
    parked: 0,
  });
  thread.lastAt++;
  const checkedBoard = build(binding, saved);
  assert.equal(checkedBoard.cards[0].bucket, "done_today");
  assert.equal(checkedBoard.cards[0].driveState, "done");
  for (const change of [{ head: "b" }, { requestId: "2" }, { action: "merge" }]) {
    assert.equal(build({ ...binding, review: { ...review, ...change } }, saved).cards[0].bucket, "ready_to_check");
  }
  for (const state of ["waiting", "failed"]) {
    assert.equal(build({ ...binding, state }, saved).cards[0].bucket, "needs_you");
  }
  thread.paused = { pubkey: viewer, name: "You" };
  assert.equal(build(binding).cards[0].bucket, "done_today");
});

test("review acknowledgements survive a cold thread, later pruning and restart", async (t) => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "board-review-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  let now = NOW;
  const old = Math.floor((NOW - RETENTION_MS) / 1000) - 86400;
  const threads = [old, NOW_SECS].map((lastAt, i) => ({
    root: hex(i + 1), openable: true, lastAt, messages: 1, agents: [],
  }));
  const create = () => createCatchupStore({
    owner: viewer, stateFile: path.join(dir, "state.json"), env: {}, now: () => now,
    currentActivity: () => ({ viewer, status: "live", refreshedAt: now,
      channels: [{ channel: opsChannel, canPost: true, threads }] }),
  });
  const watermarkId = `review:${"a".repeat(32)}`;
  for (const { root, lastAt } of threads) {
    const saved = await create().check({ channel: opsChannel, root, checkedAtMs: lastAt * 1000, watermarkId });
    assert.equal(saved.watermarkId, watermarkId);
  }
  now += RETENTION_MS + 86400000;
  threads.push({ ...threads[0], root: hex(3), lastAt: now / 1000 });
  await create().check({ channel: opsChannel, root: hex(3), checkedAtMs: now });
  const state = await create().state();
  for (const { root } of threads.slice(0, 2)) {
    assert.equal(state.watermarks[scopedThreadCheckKey(viewer, opsChannel, root)], watermarkId);
  }
});

test("viewer results, mentions and team updates keep independent visibility and counts", async (t) => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "board-result-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  // The roster facts the activity projection sends for these few agents.
  const thread = (n, starter) => ({
    get agentFacts() {
      const allStopped = this.agents.every(a => a.source === "summary" && a.state === "stopped");
      const latest = [...this.agents].sort((a, b) => b.at - a.at || (b.summaryId ?? "").localeCompare(a.summaryId ?? ""))[0];
      return { complete: true, viewerOwnsAgent: this.agents.some(a => a.owner?.pubkey === viewer), allStopped,
        latest: allStopped ? latest ?? null : null, viewerBlocked: null, active: null };
    },
    root: hex(n), lastAt: NOW_SECS - 100 + n, openable: true, messages: 2,
    starter: starter ? { pubkey: starter } : null, agents: [], rootPreview: "Question",
  });
  const answer = thread(1, viewer);
  const reply = { at: answer.lastAt, id: hex(100), author: { pubkey: otherViewer }, preview: "Answer" };
  answer.recentReplies = [reply];
  const summary = { summaryId: hex(200), pubkey: sam, owner: { pubkey: viewer }, at: answer.lastAt,
    state: "stopped", source: "summary", text: "Answer" };
  answer.agents = [summary];
  const team = thread(2, otherViewer);
  team.viewerMentioned = false;
  const unknown = thread(3, null);
  const own = thread(4, otherViewer);
  own.agents.push({ pubkey: sam, owner: { pubkey: viewer }, state: "stopped", at: own.lastAt });
  const mentioned = thread(5, otherViewer);
  const activity = { viewer, status: "live", refreshedAt: NOW,
    channels: [{ channel: opsChannel, canPost: true, threads: [team, unknown, answer, own, mentioned] }] };
  const inbox = { status: "live", items: [{ channel: opsChannel, root_id: mentioned.root,
    owner_mention: { unread: false } }] };
  const build = catchupState => buildGhostKitchenCatchupBoard({ activity, inbox, catchupState,
    nowMs: NOW, localDayStartMs: DAY_START });
  const model = build({});
  assert.equal(model.attentionCount, 0);
  assert.equal(boardSidebarLabel(model.counts), "Channels");
  assert.equal(model.counts.done_today, 5);
  assert.deepEqual(model.cards.filter(c => c.teamActivity).map(c => c.root), [team.root]);
  assert.equal(model.cards.at(-1).root, team.root);
  team.viewerMentioned = true;
  assert.equal(build({}).cards.some(c => c.teamActivity), false);
  delete team.viewerMentioned;
  assert.equal(build({}).cards.some(c => c.teamActivity), false);
  team.viewerMentioned = false;
  const card = model.cards[0];
  assert.equal(card.root, answer.root);
  const marker = () => build({}).cards.find(c => c.root === answer.root)?.newResult;
  answer.agents = [];
  reply.preview = "starting on it now";
  assert.equal(marker(), null);
  reply.preview = "[order-up-worker run=123 role=review] status";
  answer.agents = [summary];
  assert.equal(marker(), null);
  reply.preview = "which one?";
  answer.agents = [summary, { ...summary, pubkey: hex(99), owner: { pubkey: otherViewer },
    state: "needs-you", text: reply.preview }];
  assert.equal(marker(), null);
  answer.agents = [summary];
  reply.preview = "Answer";
  assert.ok(card.newResult);
  assert.equal(card.canCheck, false);
  assert.equal(build(null).cards.some(c => c.newResult), false);
  const store = () => createCatchupStore({ owner: viewer, currentActivity: () => activity,
    stateFile: path.join(dir, "state.json"), env: {}, now: () => NOW });
  await store().check({ channel: opsChannel, root: answer.root,
    checkedAtMs: card.newResult.activityMs, watermarkId: card.newResult.watermarkId });
  const saved = await store().state();
  activity.status = "error";
  await assert.rejects(store().state(), /activity unavailable/);
  activity.status = "live";
  const recovered = await store().state();
  assert.equal(build(recovered).cards.find(c => c.root === answer.root).newResult, null);
  assert.equal(saved.checked[card.key], undefined);
  const read = () => build(saved).cards.find(c => c.root === answer.root);
  assert.equal(read().newResult, null);
  assert.equal(read().checkedAtMs, null);
  inbox.status = "stale";
  assert.equal(read().newResult, null);
  inbox.status = "live";
  answer.recentReplies = [];
  answer.agents = [{ pubkey: sam, owner: { pubkey: viewer }, at: answer.lastAt,
    state: "stopped", source: "summary", text: "Answer" }];
  assert.equal(read().newResult, null);
  answer.agents = [];
  answer.recentReplies = [reply];
  assert.equal(read().newResult, null);
  answer.paused = { pubkey: viewer, name: "You" };
  assert.equal(build({}).cards.some(c => c.newResult), false);
  answer.paused = null;
  reply.id = hex(102);
  answer.agents = [summary];
  assert.equal(read().newResult, null);
  answer.lastAt++;
  reply.at++;
  reply.id = hex(101);
  assert.equal(read().newResult, null);
  summary.summaryId = hex(201);
  const revised = read().newResult;
  assert.ok(revised);
  await store().check({ channel: opsChannel, root: answer.root,
    checkedAtMs: revised.activityMs, watermarkId: revised.watermarkId });
  const replay = await store().state();
  const replayMarker = () => build(replay).cards.find(c => c.root === answer.root).newResult;
  assert.equal(replayMarker(), null);
  summary.summaryId = hex(200);
  assert.equal(replayMarker(), null);
  // A second client's late open of the older same-second revision, or of an older second.
  for (const [activityMs, watermarkId] of [
    [revised.activityMs, `result:summary:${hex(200)}`],
    [revised.activityMs - 1000, `result:summary:${hex(999)}`],
  ]) {
    const late = await store().check({ channel: opsChannel, root: answer.root, checkedAtMs: activityMs, watermarkId });
    assert.equal(late.watermarkId, revised.watermarkId);
    assert.equal(late.checkedAtMs, revised.activityMs);
  }
  summary.summaryId = hex(201);
  assert.equal(build(await store().state()).cards.find(c => c.root === answer.root).newResult, null);
  summary.summaryId = hex(200);
  summary.at++;
  // A later second wins even with a lower summary ID, including after another stale open.
  const next = build(await store().state()).cards.find(c => c.root === answer.root).newResult;
  assert.ok(next);
  for (const result of [next, revised]) {
    const ack = await store().check({ channel: opsChannel, root: answer.root,
      checkedAtMs: result.activityMs, watermarkId: result.watermarkId });
    assert.equal(ack.checkedAtMs, next.activityMs);
    assert.equal(ack.watermarkId, next.watermarkId);
  }
  assert.equal(build(await store().state()).cards.find(c => c.root === answer.root).newResult, null);
  answer.starter = null;
  assert.equal(read().newResult, null);
  assert.equal(read().teamActivity, false);
  answer.starter = { pubkey: viewer };
  activity.channels[0].canPost = false;
  assert.equal(read().newResult, null);
  assert.equal(build(saved).cards.some(c => c.teamActivity), false);
});

test("ThreadDriveState projects all 5 states, keeps needs_owner === attentionCount, and excludes Order Up Expediter threads", () => {
  assert.deepEqual(THREAD_DRIVE_STATES, ["driving", "waiting_external", "needs_owner", "done", "parked"]);
  assert.ok(EXPEDITER_SCOPE_LINE.includes("Keeps active work moving"));
  assert.equal(isOrderUpExpediterText("You are the **Order Up Expediter** thread — keeps active work moving"), true);
  assert.equal(isOrderUpExpediterText("**Order Up Expediter** (shadow): 1 new proposal"), true);
  assert.equal(isOrderUpWorkerText("Order Up Expediter · shadow digest"), true);
  assert.equal(isOrderUpExpediterText("Regular workspace thread"), false);

  assert.equal(deriveThreadDriveState({ isNeedsYou: true, paused: true, hasWorkingAgent: true }), "needs_owner");
  assert.equal(deriveThreadDriveState({ ready: true }), "needs_owner");
  assert.equal(deriveThreadDriveState({ paused: true, hasWorkingAgent: true }), "parked");
  assert.equal(deriveThreadDriveState({ hasWorkingAgent: true }), "driving");
  assert.equal(deriveThreadDriveState({ linkedState: "running" }), "driving");
  assert.equal(deriveThreadDriveState({ hasWaitingAgent: true }), "waiting_external");
  assert.equal(deriveThreadDriveState({ hasOpenUnmergedPr: true }), "waiting_external");
  assert.equal(deriveThreadDriveState({}), "done");

  const rNeeds = hex(61);
  const rDriving = hex(62);
  const rWaiting = hex(63);
  const rParked = hex(64);
  const rDone = hex(65);
  const rExpediter = hex(66);
  const rExpediterInbox = hex(67);

  const activity = {
    status: "live",
    marker: { epoch, sequence: 10 },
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
            root: rNeeds,
            messages: 2,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 60,
            lastAuthor: hex(201),
            lastPreview: "Approve rollout?",
            rootPreview: "Rollout approval",
            agents: [
              { pubkey: hex(201), name: "Ops", owner: { pubkey: viewer, name: "You" }, state: "needs-you", reason: "", source: "summary", at: NOW_SECS - 60, text: "Approve rollout?" },
            ],
          },
          {
            root: rDriving,
            messages: 2,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 90,
            lastAuthor: hex(202),
            lastPreview: "Running tests",
            rootPreview: "Active build",
            agents: [
              { pubkey: hex(202), name: "Coder", owner: { pubkey: viewer, name: "You" }, state: "working", reason: "", source: "summary", at: NOW_SECS - 90, text: "Running tests" },
            ],
          },
          {
            root: rWaiting,
            messages: 2,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 120,
            lastAuthor: hex(203),
            lastPreview: "Waiting on CI",
            rootPreview: "Waiting PR",
            agents: [
              { pubkey: hex(203), name: "Reviewer", owner: { pubkey: viewer, name: "You" }, state: "waiting", reason: "", source: "summary", at: NOW_SECS - 120, text: "Waiting on CI" },
            ],
          },
          {
            root: rParked,
            messages: 2,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 150,
            lastAuthor: viewer,
            lastPreview: "Paused for now",
            rootPreview: "Parked task",
            paused: { pubkey: viewer, name: "You" },
          },
          {
            root: rDone,
            messages: 2,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 180,
            lastAuthor: hex(204),
            lastPreview: "All done",
            rootPreview: "Finished task",
            agents: [
              { pubkey: hex(204), name: "Helper", owner: { pubkey: viewer, name: "You" }, state: "stopped", reason: "", source: "summary", at: NOW_SECS - 180, text: "All done" },
            ],
          },
          {
            root: rExpediter,
            messages: 2,
            people: ["You"],
            starter: { pubkey: viewer, name: "You" },
            participants: [{ pubkey: viewer, name: "You" }],
            openable: true,
            lastAt: NOW_SECS - 30,
            lastAuthor: hex(205),
            lastPreview: "**Order Up Expediter** (shadow): 2 proposals",
            rootPreview: "You are the **Order Up Expediter** thread — keeps active work moving",
          },
        ],
      },
    ],
  };

  const inbox = {
    status: "live",
    error: null,
    supported: true,
    items: [
      {
        type: "thread",
        channel: opsChannel,
        root_id: rExpediterInbox,
        latest_event_id: hex(301),
        latest_event_time: NOW_SECS - 20,
        mentioning_author: hex(205),
        mentioned_key: viewer,
        preview: "**Order Up Expediter** (shadow): digest",
        unread: true,
        owner_mention: {
          event_id: hex(301),
          event_time: NOW_SECS - 20,
          author: hex(205),
          preview: "**Order Up Expediter** (shadow): digest",
          unread: true,
        },
      },
    ],
  };

  const board = buildGhostKitchenCatchupBoard({
    activity,
    inbox,
    nowMs: NOW,
    localDayStartMs: DAY_START,
  });

  // Expediter threads and inbox fallbacks must never appear as workspace cards or pollute attentionCount.
  assert.equal(board.cards.some((c) => c.root === rExpediter || c.root === rExpediterInbox), false);
  const byRoot = Object.fromEntries(board.cards.map((c) => [c.root, c.driveState]));
  assert.equal(byRoot[rNeeds], "needs_owner");
  assert.equal(byRoot[rDriving], "driving");
  assert.equal(byRoot[rWaiting], "waiting_external");
  assert.equal(byRoot[rParked], "parked");
  assert.equal(byRoot[rDone], "done");
  assert.deepEqual(board.driveCounts, {
    driving: 1,
    waiting_external: 1,
    needs_owner: 1,
    done: 1,
    parked: 1,
  });
  assert.equal(board.driveCounts.needs_owner, board.attentionCount);
});

test("readOrderUpSummary and parseOrderUpExpediterSummary strictly parse aggregate expediter telemetry", async () => {
  assert.equal(parseOrderUpExpediterSummary(null), null);
  assert.equal(parseOrderUpExpediterSummary({ mode: "bogus" }), null);
  assert.equal(parseOrderUpExpediterSummary({ mode: "shadow", corrupt: "true" }), null);
  assert.equal(parseOrderUpExpediterSummary({ mode: "shadow", pendingProposalsCount: -1 }), null);
  assert.equal(
    parseOrderUpExpediterSummary({
      mode: "shadow",
      pendingProposalsCount: 1,
      pending_proposals_count: 2,
    }),
    null,
  );
  assert.equal(
    parseOrderUpExpediterSummary({
      mode: "shadow",
      driveCounts: { driving: 1, waitingExternal: 0, needsOwner: 0, done: 0, parked: 0 },
      drive_counts: { driving: 1, waiting_external: 0, needs_owner: 0, done: 0, parked: 0 },
    }),
    null,
  );
  assert.equal(
    parseOrderUpExpediterSummary({
      mode: "shadow",
      drive_counts: { driving: 1, waiting_external: -2, needs_owner: 0, done: 0, parked: 0 },
    }),
    null,
  );

  // Valid snake_case payload from Rust server.
  assert.deepEqual(
    parseOrderUpExpediterSummary({
      mode: "shadow",
      corrupt: false,
      pending_proposals_count: 3,
      drive_counts: { driving: 2, waiting_external: 4, needs_owner: 1, done: 9, parked: 0 },
    }),
    {
      mode: "shadow",
      corrupt: false,
      pendingProposalsCount: 3,
      driveCounts: { driving: 2, waitingExternal: 4, needsOwner: 1, done: 9, parked: 0 },
    },
  );

  // Corrupt ledger scrubs counts to null/0 and preserves corrupt=true without passing untrusted error strings.
  assert.deepEqual(
    parseOrderUpExpediterSummary({
      mode: "shadow",
      corrupt: true,
      pendingProposalsCount: 99,
      driveCounts: { driving: 5, waitingExternal: 5, needsOwner: 5, done: 5, parked: 5 },
    }),
    {
      mode: "shadow",
      corrupt: true,
      pendingProposalsCount: 0,
      driveCounts: null,
    },
  );

  // Full loopback probe through readOrderUpSummary preserves backwards compatibility and strict validation.
  const okWithExpediter = await readOrderUpSummary({
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    fetchImpl: async () => ({
      ok: true,
      text: async () =>
        JSON.stringify({
          needsYouCount: 1,
          hostAlias: "lab",
          fleetEnabled: true,
          expediter: {
            mode: "shadow",
            corrupt: false,
            pending_proposals_count: 2,
            drive_counts: { driving: 3, waiting_external: 1, needs_owner: 1, done: 5, parked: 0 },
          },
        }),
    }),
  });
  assert.deepEqual(okWithExpediter?.summary?.expediter, {
    mode: "shadow",
    corrupt: false,
    pendingProposalsCount: 2,
    driveCounts: { driving: 3, waitingExternal: 1, needsOwner: 1, done: 5, parked: 0 },
  });

  // Malformed expediter block degrades gracefully to expediter: null without dropping summary.
  const malformedExpediter = await readOrderUpSummary({
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    fetchImpl: async () => ({
      ok: true,
      text: async () =>
        JSON.stringify({
          needsYouCount: 0,
          hostAlias: "lab",
          fleetEnabled: false,
          expediter: { mode: "unknown" },
        }),
    }),
  });
  assert.equal(malformedExpediter?.summary?.needsYouCount, 0);
  assert.equal(malformedExpediter?.summary?.expediter, null);
});
