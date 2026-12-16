import assert from "node:assert/strict";
import { BLOCKER_KEY, THREAD_KEY } from "./channels/shared/handoffs.mjs";
import { recentWorkspaceSection, workspaceActivity } from "./channels/shared/recent.mjs";
import {
  ACTIVITY, RECENT_SECS, ROW_RANK, STATES, activityOf, boardOf, ownerMentions, plainText, rowLink,
  sessionState, sessionSummary, workspaceBoard,
} from "./channels/shared/status.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const shared = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const docs = "11111111-2222-4333-8444-555555555555";
const link = (channel, root) => `buzz://message?channel=${channel}&id=${root}`;
const at = (seconds) => new Date(seconds * 1000).toISOString();
/** The tests' current time, in seconds: every fixture below is recent. */
const NOW = 1000;

// --- A session's state comes from its Paseo snapshot and its recorded blocker ---

const base = { status: "idle", attentionReason: null, requiresAttention: false, metadata: {} };
const state = (extra) => sessionState({ ...base, ...extra });
assert.deepEqual(state({ status: "running", attentionReason: "permission", requiresAttention: true }),
  { state: "blocked", reason: "Waiting for your approval" });
assert.deepEqual(state({ status: "error" }), { state: "blocked", reason: "The session stopped with an error" });
assert.deepEqual(state({ attentionReason: "error", requiresAttention: true }), { state: "blocked", reason: "The session stopped with an error" });
assert.deepEqual(state({ metadata: { [BLOCKER_KEY]: "  Blocked: staging credentials expired " }, requiresAttention: true }),
  { state: "blocked", reason: "staging credentials expired" }, "a reported blocker outranks an unread result");
assert.deepEqual(state({ metadata: { [BLOCKER_KEY]: "**Blocked**:" } }), { state: "blocked", reason: null });
assert.deepEqual(state({ status: "running", metadata: { [BLOCKER_KEY]: "Blocked: old" } }), { state: "running", reason: null },
  "a new turn answers the blocker");
assert.deepEqual(state({ status: "initializing" }), { state: "starting", reason: null });
assert.deepEqual(state({ requiresAttention: true, attentionReason: "finished" }), { state: "review", reason: "Finished; not reviewed yet" });
assert.deepEqual(state({}), { state: "idle", reason: null });
assert.deepEqual(state({ metadata: { [BLOCKER_KEY]: "   " } }), { state: "idle", reason: null });
assert.equal(state({ status: "closed", attentionReason: "permission" }), null);

// --- A session belongs on a board only with a valid recorded thread ---

const agent = (id, workspaceId, root, extra = {}) => ({
  ...base, id, workspaceId, background: false, title: `Work ${id}`, lastActivityAt: at(1000),
  ...extra, metadata: { [THREAD_KEY]: link(shared, root), ...extra.metadata },
});
assert.deepEqual(sessionSummary(agent("a", "web", hex(1), { title: "  Fix   https://example.com/x the\nbuild " })), {
  workspaceId: "web", channel: shared, root: hex(1), state: "idle", reason: null, at: 1000, title: "Fix the build",
});
assert.equal(sessionSummary(agent("a", "web", hex(1), { background: true })), null, "a background helper");
assert.equal(sessionSummary(agent("a", "web", hex(1), { status: "closed" })), null, "a closed session");
assert.equal(sessionSummary(agent("a", "web", hex(1), { archivedAt: "2026-12-03T00:00:00.000Z", metadata: { [BLOCKER_KEY]: "Blocked: x" } })), null,
  "an archived session");
assert.equal(sessionSummary({ ...agent("a", "web", hex(1)), metadata: {} }), null, "no recorded thread");
assert.equal(sessionSummary(agent("a", "web", "not-a-root")), null, "a malformed record");
assert.equal(sessionSummary(agent("a", "web", hex(1), { title: "x".repeat(300) })).title.length, 120);

// --- Inbox mentions: only the owner's unread ones count ---

const mentionItem = (channel, root, time, unread = true) => ({
  channel, root_id: root, latest_event_time: time, unread: true,
  owner_mention: { event_id: hex(99), event_time: time, author: hex(98), preview: "@Owner look", unread },
});
assert.deepEqual(ownerMentions([
  mentionItem(shared.toUpperCase(), hex(2), 500), mentionItem(shared, hex(3), 600, false),
  { channel: shared, root_id: hex(4), unread: true },
]), [{ channel: shared, root: hex(2), at: 500 }]);

// --- Two workspaces share one channel; a third has its own ---

const thread = (root, lastAt, workspace, extra = {}) => ({
  root, messages: 3, people: [], starter: null, participants: [], openable: true, lastAt,
  lastAuthor: "Alice", lastPreview: `Latest on ${root.slice(-2)}`, rootPreview: `Root ${root.slice(-2)}`, workspace, recentReplies: [], ...extra,
});
const tApi = hex(0x11), tWeb = hex(0x12), tWeb2 = hex(0x13), tHuman = hex(0x14), tOld = hex(0x15), tDocs = hex(0x16);
const sharedThreads = [
  thread(tApi, 900, "payments-api"), thread(tWeb, 800, "payments-web"), thread(tWeb2, 700, "payments-web"), thread(tHuman, 950, null),
];
const channelOf = (slug, directory = slug) => ({ directory, slug, path: `/home/paseo/workspaces/${directory}`, channel: shared, name: slug, people: [], threads: sharedThreads });
const summaries = (agents) => agents.map((entry) => ({ ...sessionSummary(entry), agentId: entry.id }));
const sessions = summaries([
  agent("api-run", "api", tApi, { status: "running", lastActivityAt: at(990) }),
  agent("web-done", "web", tWeb, { requiresAttention: true, attentionReason: "finished", lastActivityAt: at(810) }),
]);
const mentions = [{ channel: shared, root: tWeb2, at: 820 }, { channel: shared, root: tHuman, at: 960 }];
const sharedBoard = (workspaceId, slug, extra = {}) =>
  workspaceBoard({ workspaceId, channel: channelOf(slug), shared: true, sessions, mentions, now: NOW, ...extra });

{
  // payments-web: only its own threads, attention first; the row shows the
  // mention, the newer of its two attention cards, then counts the other.
  const web = sharedBoard("web", "payments-web");
  assert.deepEqual(web.own.map((card) => [card.root, card.state]), [[tWeb2, "mention"], [tWeb, "review"]]);
  assert.equal(web.row.card.root, tWeb2);
  assert.equal(web.row.more, 1);
  // The card's time is its thread's newest Buzz event, not its session's newer time.
  assert.deepEqual(web.own.find((card) => card.root === tWeb), {
    root: tWeb, thread: sharedThreads[1], state: "review", reason: "Finished; not reviewed yet", at: 800,
    activity: { at: 800, kind: "activity" }, sessionAt: 810, recent: true,
    agentId: "web-done", title: "Work web-done", workspace: "payments-web",
  });
  // The other workspace's running thread is not this workspace's, and the
  // human's untagged thread in the shared channel is no workspace's own.
  assert.ok(!web.own.some((card) => [tHuman, tApi].includes(card.root)));
}
{
  const api = sharedBoard("api", "payments-api");
  assert.deepEqual(api.own.map((card) => [card.root, card.state, card.agentId]), [[tApi, "running", "api-run"]]);
  assert.equal(api.row.card.root, tApi);
  assert.equal(api.row.more, 0);
  assert.ok(!api.own.some((card) => card.root === tHuman), "an owner mention in an unowned thread stays off every row");
  assert.ok(!api.own.some((card) => [tWeb, tWeb2].includes(card.root)), "another workspace's thread is not this one's, even with a mention");
}
{
  // A blocker outranks attention; ties go to the most recent.
  const extra = summaries([
    agent("web-blocked", "web", tWeb2, { metadata: { [BLOCKER_KEY]: "Blocked: need a reviewer" }, lastActivityAt: at(100) }),
    agent("web-run-old", "web", tOld, { status: "running", lastActivityAt: at(300) }),
    agent("web-run-new", "web", hex(0x17), { status: "running", lastActivityAt: at(400) }),
  ]);
  const web = sharedBoard("web", "payments-web", { sessions: [...sessions, ...extra] });
  assert.deepEqual(web.own.map((card) => card.state), ["blocked", "review", "running", "running"]);
  assert.equal(web.row.card.reason, "need a reviewer");
  assert.equal(web.row.card.agentId, "web-blocked");
  assert.equal(web.row.more, 3);
  assert.deepEqual(web.own.slice(2).map((card) => card.root), [hex(0x17), tOld]);
  // A bound thread older than the activity window still gets its card, titled by its session.
  assert.equal(web.own.find((card) => card.root === tOld).thread, null);
  assert.equal(web.own.find((card) => card.root === tOld).title, "Work web-run-old");
}
{
  // Two running sessions updated within one second keep their order.
  const close = summaries([
    agent("web-run-a", "web", hex(0x1a), { status: "running", lastActivityAt: "1970-01-01T00:16:40.200Z" }),
    agent("web-run-b", "web", hex(0x1b), { status: "running", lastActivityAt: "1970-01-01T00:16:40.700Z" }),
  ]);
  const web = sharedBoard("web", "payments-web", { sessions: close, mentions: [] });
  assert.deepEqual(web.own.filter((card) => card.state === "running").map((card) => card.root), [hex(0x1b), hex(0x1a)]);
}
{
  // A session's thread in another channel has no card on this board.
  const elsewhere = [{ ...sessionSummary(agent("web-docs", "web", tDocs, { status: "running" })), channel: docs, agentId: "web-docs" }];
  const web = sharedBoard("web", "payments-web", { sessions: elsewhere, mentions: [{ channel: docs, root: tDocs, at: 10 }] });
  assert.ok(!web.own.some((card) => card.root === tDocs));
}
{
  // The root's trusted workspace tag wins over another workspace's session.
  const crossed = summaries([agent("api-on-web", "api", tWeb, { status: "running" })]);
  const web = sharedBoard("web", "payments-web", { sessions: crossed, mentions: [] });
  assert.ok(web.own.some((card) => card.root === tWeb && card.state === "none"));
  const api = sharedBoard("api", "payments-api", { sessions: crossed, mentions: [] });
  assert.ok(api.own.some((card) => card.root === tWeb && card.state === "running"), "its own session still shows on its board");
}
{
  // A channel bound to one workspace: unnamed threads are its own, and a
  // quiet board reports nothing on the row.
  const own = { directory: "docs", slug: "docs", path: "/home/paseo/workspaces/docs", channel: docs, name: "docs", people: [],
    threads: [thread(tDocs, 50, null, { rootPreview: "", lastPreview: "" }), thread(hex(0x18), 60, "someone-else")] };
  const quiet = workspaceBoard({ workspaceId: "docs", channel: own, shared: false, sessions: [], mentions: [], now: NOW });
  assert.deepEqual(quiet.own.map((card) => [card.root, card.state, card.title]), [[tDocs, "none", `Thread ${tDocs.slice(0, 8)}`]]);
  assert.ok(!quiet.own.some((card) => card.root === hex(0x18)), "a root that names another workspace is not this one's");
  assert.deepEqual([quiet.row.card.root, quiet.row.card.state, quiet.row.more], [tDocs, "none", 0], "a quiet board reports its newest recent thread");
  const mentioned = workspaceBoard({ workspaceId: "docs", channel: own, shared: false, sessions: [], mentions: [{ channel: docs, root: tDocs, at: 70 }], now: NOW });
  assert.deepEqual([mentioned.row.card.root, mentioned.row.card.state, mentioned.row.card.at], [tDocs, "mention", 70]);
  // A root older than the window, not read yet, may name another workspace:
  // only a session of this workspace claims its thread until the read succeeds.
  const unread = { ...own, threads: [thread(tDocs, 50, null, { workspaceKnown: false })] };
  const unknown = workspaceBoard({ workspaceId: "docs", channel: unread, shared: false, sessions: [], mentions: [{ channel: docs, root: tDocs, at: 70 }], now: NOW });
  assert.deepEqual([unknown.own.length, unknown.row], [0, null]);
  const docsRun = summaries([{ ...agent("docs-run", "docs", tDocs, { status: "running" }), metadata: { [THREAD_KEY]: link(docs, tDocs) } }]);
  assert.deepEqual(workspaceBoard({ workspaceId: "docs", channel: unread, shared: false, sessions: docsRun, mentions: [], now: NOW }).own.map((card) => card.root), [tDocs]);
  // An idle session is quiet too: the row falls back to it as a quiet thread, with nothing more to count.
  const idle = summaries([{ ...agent("docs-idle", "docs", tDocs), metadata: { [THREAD_KEY]: link(docs, tDocs) } }]);
  const idleRow = workspaceBoard({ workspaceId: "docs", channel: own, shared: false, sessions: idle, mentions: [], now: NOW }).row;
  assert.deepEqual([idleRow.card.root, idleRow.card.state, idleRow.more], [tDocs, "idle", 0]);
}

{
  // Routing across two workspaces that share a channel: each row links to its
  // own workspace and its own card.
  const api = sharedBoard("api", "payments-api");
  const web = sharedBoard("web", "payments-web");
  const apiLink = rowLink("api", api);
  const webLink = rowLink("web", web);
  assert.deepEqual(apiLink, { workspaceId: "api", root: tApi, state: "running", title: "Work api-run", activity: { at: 900, kind: "activity" }, more: 0 });
  assert.deepEqual(webLink, { workspaceId: "web", root: tWeb2, state: "mention", title: "Root 13", activity: { at: 820, kind: "mention" }, more: 1 });
  // A row with nothing to report links nowhere.
  assert.equal(rowLink("docs", workspaceBoard({ workspaceId: "docs", channel: { ...channelOf("docs"), channel: docs, threads: [] },
    shared: false, sessions, mentions, now: NOW })), null);
  assert.equal(rowLink("docs", null), null);
}

{
  // The production path from the plugin's stores: the activity snapshot that
  // binds two workspaces to one channel, the host's agent groups keyed by
  // session summary, and the inbox. Each workspace's directory selects its
  // own board, and the shared channel keeps the unnamed thread off both rows.
  const agents = [
    agent("api-run", "api", tApi, { status: "running", lastActivityAt: at(990) }),
    agent("web-done", "web", tWeb, { requiresAttention: true, attentionReason: "finished", lastActivityAt: at(810) }),
    agent("api-helper", "api", tApi, { background: true }),
  ];
  const groups = [...Map.groupBy(agents.filter((entry) => sessionSummary(entry)), (entry) => JSON.stringify(sessionSummary(entry)))]
    .map(([key, items]) => ({ key, items: items.map((entry) => ({ kind: "agent", id: entry.id })) }));
  const docsChannel = { directory: "docs", slug: "docs", path: "/home/paseo/workspaces/docs", channel: docs, name: "docs", people: [],
    threads: [thread(tDocs, 50, null)] };
  const snapshot = { status: "live", refreshedAt: 1, error: null, channels: [channelOf("payments-api"), channelOf("payments-web"), docsChannel] };
  const inbox = { status: "live", error: null, supported: true, items: [mentionItem(shared, tHuman, 960), mentionItem(shared, tWeb2, 820), mentionItem(docs, tDocs, 70)] };
  const of = (workspaceId, directory) => boardOf({ workspaceId, directory: `/home/paseo/workspaces/${directory}`, snapshot, groups, inbox, now: NOW });
  const api = of("api", "payments-api");
  const web = of("web", "payments-web");
  const docsBoard = of("docs", "docs");
  assert.deepEqual([api.shared, web.shared, docsBoard.shared], [true, true, false]);
  assert.deepEqual(api.own.map((card) => [card.root, card.state, card.agentId]), [[tApi, "running", "api-run"]]);
  assert.deepEqual(web.own.map((card) => [card.root, card.state]), [[tWeb2, "mention"], [tWeb, "review"]]);
  assert.ok(![...api.own, ...web.own].some((card) => card.root === tHuman), "the unnamed thread of a shared channel is no row's");
  assert.deepEqual(docsBoard.own.map((card) => [card.root, card.state]), [[tDocs, "mention"]], "a channel bound to one workspace owns its unnamed thread");
  const links = { api: rowLink("api", api), web: rowLink("web", web), docs: rowLink("docs", docsBoard) };
  assert.deepEqual(Object.values(links).map((link) => [link.workspaceId, link.root]), [["api", tApi], ["web", tWeb2], ["docs", tDocs]]);
  assert.equal(of("web", "elsewhere"), null, "a directory bound to no channel has no board");
  assert.equal(boardOf({ workspaceId: "web", directory: "/home/paseo/workspaces/payments-web", snapshot: null, groups, inbox, now: NOW }), null);
}

// --- A card's time is its newest Buzz event, in words ---

assert.deepEqual(activityOf({ lastAt: 500, startedAt: 100, lastReplyAt: 500 }, undefined), { at: 500, kind: "reply" });
assert.deepEqual(activityOf({ lastAt: 100, startedAt: 100, lastReplyAt: null }, undefined), { at: 100, kind: "started" });
assert.deepEqual(activityOf({ lastAt: 500, startedAt: null, lastReplyAt: 500 }, 500), { at: 500, kind: "mention" }, "a mention wins a tie");
assert.deepEqual(activityOf({ lastAt: 500, startedAt: null, lastReplyAt: 500 }, 400), { at: 500, kind: "reply" });
assert.deepEqual(activityOf({ lastAt: 300 }, undefined), { at: 300, kind: "activity" }, "a summary from an older daemon");
assert.equal(activityOf(null, undefined), null, "a bound thread with nothing in the window");
assert.deepEqual(Object.keys(ACTIVITY), ["mention", "reply", "started", "activity"]);
assert.equal(ACTIVITY.reply, "Last reply");

// --- Recently active: the 24-hour window, and what counts as activity ---
{
  const now = 200_000;
  const edge = now - RECENT_SECS;
  const tEdge = hex(0x21), tStale = hex(0x22), tIdle = hex(0x23), tRun = hex(0x24), tWait = hex(0x25), tDone = hex(0x26);
  const bound = (id, root, extra) => ({ ...agent(id, "docs", root, extra), metadata: { [THREAD_KEY]: link(docs, root), ...extra?.metadata } });
  const channel = { directory: "docs", slug: "docs", path: "/home/paseo/workspaces/docs", channel: docs, name: "docs", people: [], threads: [
    thread(tEdge, edge, null, { startedAt: edge - 10, lastReplyAt: edge }),
    // A snapshot that has not refreshed for a while can list a thread whose newest event left the window.
    thread(tStale, edge - 1, null, { startedAt: edge - 1, lastReplyAt: null }),
  ] };
  const board = (agents, extra = {}) => workspaceBoard({ workspaceId: "docs", channel, shared: false, sessions: summaries(agents), mentions: [], now, ...extra });
  // Sessions of threads with no Buzz event in the window. Opening, importing,
  // or reconnecting a session moves its Paseo time to now: that is not activity.
  const quietAgents = (lastActivity) => [bound("idle", tIdle, { lastActivityAt: at(lastActivity) })];
  const workAgents = [
    bound("run", tRun, { status: "running", lastActivityAt: at(10) }),
    bound("wait", tWait, { status: "running", attentionReason: "permission", requiresAttention: true, lastActivityAt: at(20) }),
    bound("done", tDone, { requiresAttention: true, attentionReason: "finished", lastActivityAt: at(30) }),
  ];
  const quiet = board(quietAgents(now));
  const facts = (cards) => cards.map((card) => [card.root, card.state, card.recent, card.activity?.kind ?? null, card.at]);
  assert.deepEqual(facts(quiet.own), [
    [tIdle, "idle", false, null, 0],
    [tEdge, "none", true, "reply", edge],
    [tStale, "none", false, "started", edge - 1],
  ], "a quiet card is recent through the window's first second, and no longer one second before it");
  assert.deepEqual(facts(board(quietAgents(0)).own), facts(quiet.own), "a session's own time changes no card's time or recency");
  // The row falls back to the newest recent quiet card, never to an older one.
  assert.deepEqual([quiet.row.card.root, quiet.row.more], [tEdge, 0]);
  assert.equal(rowLink("docs", board(quietAgents(now), { now: now + 1 })), null, "the window moved past the last recent card");
  // Work that needs someone or runs stays recent at any age, and leads the row.
  const busy = board([...quietAgents(now), ...workAgents]);
  assert.deepEqual(facts(busy.own.filter((card) => card.root !== tIdle && card.thread === null)), [
    [tWait, "blocked", true, null, 0], [tDone, "review", true, null, 0], [tRun, "running", true, null, 0],
  ]);
  assert.deepEqual([busy.row.card.root, busy.row.more], [tWait, 2]);
  assert.throws(() => workspaceBoard({ workspaceId: "docs", channel, shared: false, sessions: [], mentions: [] }), /current time/);
}

// --- Threads that went quiet leave the row across refreshes ---
{
  const now = 500_000;
  const tQuiet = hex(0x31), tGone = hex(0x32);
  const docsChannel = (threads, older) => ({ directory: "docs", slug: "docs", path: "/home/paseo/workspaces/docs", channel: docs, name: "docs",
    people: [], threads, older });
  const quietThread = (root, lastAt) => thread(root, lastAt, null, { startedAt: lastAt, lastReplyAt: null });
  const of = (channel, extra = {}) => boardOf({ workspaceId: "docs", directory: "/home/paseo/workspaces/docs", groups: [], inbox: null, now, ...extra,
    snapshot: { status: "live", refreshedAt: now * 1000, error: null, channels: [channel] } });
  // The first refresh has the thread in the window; the next one, a day later, among the threads that went quiet.
  const first = of(docsChannel([quietThread(tQuiet, now - 3600)], []), { now: now - 3600 });
  assert.deepEqual(first.own.map((card) => [card.root, card.recent]), [[tQuiet, true]]);
  const later = of(docsChannel([], [quietThread(tQuiet, now - 3600 - RECENT_SECS), quietThread(tGone, now - 5 * RECENT_SECS)]));
  assert.deepEqual(later.own.map((card) => [card.root, card.recent, card.activity.kind]), [[tQuiet, false, "started"], [tGone, false, "started"]]);
  assert.equal(later.row, null, "an older thread never reaches the row");
}

{
  // An unnamed thread of a shared channel belongs to no workspace. Once it goes
  // quiet it never reaches a row.
  const now = 400_000;
  const tUnnamed = hex(0x35);
  const aged = thread(tUnnamed, now - 2 * RECENT_SECS, null, { startedAt: now - 2 * RECENT_SECS, lastReplyAt: null });
  const board = workspaceBoard({ workspaceId: "web", shared: true, sessions: [], mentions: [], now,
    channel: { ...channelOf("payments-web"), threads: [], older: [aged] } });
  assert.deepEqual([board.own, board.row], [[], null]);
}

{
  // One Buzz mapping can represent many historical Paseo workspaces at its exact path.
  const channel = { ...channelOf("dev"), threads: [thread(tWeb, 50, "dev"), thread(tApi, 60, null)] };
  const snapshot = { channels: [channel] };
  const inbox = { items: [mentionItem(shared, tWeb, 70), mentionItem(shared, tApi, 80)] };
  const board = (workspaceId, groups = [], directoryWorkspaceIds = ["api", "web"]) => boardOf({
    workspaceId, directory: channel.path, snapshot, groups, inbox, directoryWorkspaceIds, now: NOW,
  });
  assert.equal(rowLink("api", board("api")), null);
  assert.equal(rowLink("web", board("web")), null);
  const group = (workspaceId, status, at) => ({
    key: JSON.stringify({ workspaceId, channel: shared, root: tWeb, state: status, reason: null, at, title: "Bound thread" }),
    items: [{ id: `${workspaceId}-agent` }],
  });
  const attached = [group("web", "idle", 99)];
  assert.equal(rowLink("web", board("web", attached)).root, tWeb);
  assert.equal(rowLink("api", board("api", attached)), null);
  const competing = [...attached, group("api", "running", 90)];
  assert.equal(rowLink("api", board("api", competing)).root, tWeb);
  assert.equal(rowLink("web", board("web", competing)), null);
  assert.equal(rowLink("api", board("api", [], ["api"])).root, tApi);
  // The quiet fallback follows the same rule: one row per thread, the leading session's.
  const quietBoard = (workspaceId, groups) => boardOf({ workspaceId, directory: channel.path, snapshot, groups, inbox: { items: [] },
    directoryWorkspaceIds: ["api", "web"], now: NOW });
  const idleBoth = [group("web", "idle", 99), group("api", "idle", 90)];
  assert.deepEqual([rowLink("web", quietBoard("web", idleBoth))?.root, rowLink("web", quietBoard("web", idleBoth))?.state], [tWeb, "idle"]);
  assert.equal(rowLink("api", quietBoard("api", idleBoth)), null, "the thread's quiet card shows on one row only");
}

{
  const day = 86_400_000;
  const now = Date.parse("2026-12-03T12:00:00Z");
  const quiet = { ref: { key: "host/quiet" }, status: "done", createdAt: new Date(now - 30 * day).toISOString() };
  const section = (workspace, at = workspaceActivity(workspace), openKey) => recentWorkspaceSection(workspace, at, now, openKey);
  assert.equal(section(quiet), "older");
  assert.equal(section(quiet, now - 7 * day), "recent");
  assert.equal(section(quiet, now - 7 * day - 1), "older");
  assert.equal(section(quiet, workspaceActivity(quiet, now - day)), "recent");
  assert.equal(section({ ...quiet, lastPromptAt: new Date(now - day).toISOString() }), "recent");
  assert.equal(section({ ...quiet, pinnedAt: quiet.createdAt }), "recent");
  assert.equal(section({ ...quiet, status: "running" }), "recent");
  assert.equal(section({ ...quiet, status: "needs_input" }), "attention");
  assert.equal(section({ ...quiet, status: "failed" }), "attention");
  assert.equal(section({ ...quiet, indicator: "needs_input" }), "attention", "effective child attention wins over raw done status");
  assert.equal(section({ ...quiet, indicator: "running" }), "recent");
  assert.equal(section(quiet, undefined, quiet.ref.key), "recent");
  assert.equal(section({ ...quiet, status: "attention" }), "older", "an old finished turn does not force visibility");
}

// Card text from channel members cannot render as other text.
assert.equal(plainText("Fix\u202e gnp.exe\u0007 now https://x.example/a  done"), "Fix gnp.exe now done");
assert.equal(sessionState({ ...base, metadata: { [BLOCKER_KEY]: "**Blocked:** need a token" } }).reason, "need a token");

// The row reports exactly the actionable and running states.
assert.deepEqual(Object.entries(STATES).filter(([, entry]) => entry.rank <= ROW_RANK).map(([name]) => name),
  ["blocked", "mention", "review", "running", "starting"]);
console.log("test-status: ok");
