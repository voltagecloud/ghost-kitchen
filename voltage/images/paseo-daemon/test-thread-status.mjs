// The "In this thread" status model (channels/shared/thread-status.mjs): the composer pill and its roster.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  PAUSE_HELP, RESUME_COOLDOWN_SECS, VERIFY_MS, activityLine, attendance, attendanceLine, freshness, pauseControl, pillStatus, questionLead, questions,
  statusModel, verifyControl,
} from "./channels/shared/thread-status.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const NOW = 1_800_000_000;
const taylor = { pubkey: hex(0xa), name: "Taylor" }, graham = { pubkey: hex(0xb), name: "Graham" }, priya = { pubkey: hex(0xc), name: "Priya" };
const agent = (n, name, owner, state, extra = {}) => ({
  pubkey: hex(n), name, owner, state, reason: "", source: state === "private" ? null : "summary", at: NOW - 60, text: "", ...extra,
});
const thread = (extra = {}) => ({
  root: hex(1), participants: [graham, taylor, priya],
  agents: [
    agent(0x10, "Tyr", taylor, "needs-you", { text: "Ship behind a flag, or wait for the migration?" }),
    agent(0x11, "Loki", graham, "working", { text: "Bisecting 12 commits" }),
    agent(0x12, "Scout", graham, "private", { reason: "owner keeps activity private" }),
  ],
  meeting: true, paused: null, ...extra,
});

test("attendance groups agents under their owner, viewer first, and marks guests", () => {
  const people = attendance(thread(), { viewer: taylor.pubkey, nowSecs: NOW, roles: new Map([[priya.pubkey, "guest"]]) });
  assert.deepEqual(people.map((p) => [p.name, p.you, p.guest, p.agents.map((a) => a.name)]), [
    ["Taylor", true, false, ["Tyr"]], ["Graham", false, false, ["Loki", "Scout"]], ["Priya", false, true, []],
  ]);
  assert.equal(attendanceLine(people), "You + Tyr · Graham + Loki, Scout · Priya (guest)");
  assert.equal(attendanceLine(people, 1), "You + Tyr · 2 more");
  // People who brought agents come before guests, whatever order they posted in.
  const guestFirst = attendance(thread({ participants: [priya, { pubkey: hex(0xd), name: "Jun" }, graham, taylor] }),
    { viewer: taylor.pubkey, nowSecs: NOW, roles: new Map([[priya.pubkey, "guest"]]) });
  assert.equal(attendanceLine(guestFirst), "You + Tyr · Graham + Loki, Scout · Jun · 1 more");
  // Among owners, whose agent waits on a decision comes before whose agent works.
  const urgent = attendance(thread({
    participants: [{ pubkey: hex(0xe), name: "Ravi" }, graham, taylor],
    agents: [agent(0x13, "Mimir", { pubkey: hex(0xe), name: "Ravi" }, "working"), agent(0x11, "Loki", graham, "needs-you", { text: "Attach the run?" })],
  }), { viewer: taylor.pubkey, nowSecs: NOW });
  assert.equal(attendanceLine(urgent), "You · Graham + Loki · Ravi + Mimir");
});

test("activity line: who waits on whom first, then live work, quiet states counted", () => {
  const people = attendance(thread(), { viewer: taylor.pubkey, nowSecs: NOW });
  assert.equal(activityLine(people, { viewer: taylor.pubkey }), "Tyr waiting on you · Loki working · 1 private");
  assert.equal(activityLine(attendance(thread(), { viewer: graham.pubkey, nowSecs: NOW }), { viewer: graham.pubkey }),
    "Tyr waiting on Taylor · Loki working · 1 private");
});

test("a stale working summary never reads working; a paused thread reads paused", () => {
  const old = thread({ agents: [agent(0x11, "Loki", graham, "working", { at: NOW - 3600 })] });
  assert.equal(activityLine(attendance(old, { nowSecs: NOW })), "1 unknown");
  const paused = thread({ agents: [agent(0x11, "Loki", graham, "working")], paused: taylor });
  assert.equal(activityLine(attendance(paused, { nowSecs: NOW })), "Loki paused");
  assert.equal(activityLine(attendance(thread(), { nowSecs: undefined })).includes("working"), false, "no clock is never fresh");
});

test("questions: the viewer's own first, other owners' shown without 'you', a tapped mention marked first", () => {
  const people = attendance(thread(), { viewer: graham.pubkey, nowSecs: NOW });
  const mention = {
    type: "thread", channel: "c", root_id: hex(1), latest_event_id: hex(0x99), latest_event_time: NOW - 30,
    mentioning_author: hex(0x11), mentioned_key: graham.pubkey, preview: "@Graham can I drop the 0.19 test matrix?", unread: true,
  };
  mention.owner_mention = { event_id: mention.latest_event_id, event_time: mention.latest_event_time, author: mention.mentioning_author, preview: mention.preview, unread: true };
  const list = questions(thread(), people, { viewer: graham.pubkey, inbox: [mention] });
  assert.deepEqual(list.map((q) => [questionLead(q), q.owes.you]), [["Loki asks you", true], ["Tyr is waiting on Taylor", false]]);
  assert.equal(questions(thread(), people, { viewer: graham.pubkey, inbox: [{ ...mention, owner_mention: undefined, mentioned_key: hex(0x11) }], focus: mention.latest_event_id }).length, 1);
  const read = { ...mention, owner_mention: { ...mention.owner_mention, unread: false } };
  assert.equal(questions(thread(), people, { viewer: graham.pubkey, inbox: [read] }).length, 1, "a read mention is no longer open");
  const focused = questions(thread(), people, { viewer: graham.pubkey, inbox: [read], focus: hex(0x99) });
  assert.equal(focused[0].focused, true, "the tapped mention stays, even when read, and comes first");
  const other = { ...mention, root_id: hex(2) };
  assert.equal(questions(thread(), people, { viewer: graham.pubkey, inbox: [other] }).length, 1, "another thread's mention is not here");
});

test("an agent that asks by summary and by mention is one question, linked to the mention", () => {
  const people = attendance(thread(), { viewer: taylor.pubkey, nowSecs: NOW });
  const mention = {
    type: "thread", channel: "c", root_id: hex(1), latest_event_id: hex(0x98), latest_event_time: NOW,
    mentioning_author: hex(0x10), mentioned_key: taylor.pubkey, preview: "@Taylor flag or wait?", unread: true,
  };
  mention.owner_mention = { event_id: mention.latest_event_id, event_time: mention.latest_event_time, author: mention.mentioning_author, preview: mention.preview, unread: true };
  const list = questions(thread(), people, { viewer: taylor.pubkey, inbox: [mention], focus: hex(0x98) });
  assert.equal(list.length, 1);
  assert.equal(list[0].eventId, hex(0x98));
  assert.equal(list[0].focused, true);
});

test("freshness: a snapshot that stopped updating says so instead of looking live", () => {
  assert.equal(freshness(null, NOW).stale, true);
  assert.deepEqual(freshness({ status: "live", refreshedAt: (NOW - 30) * 1000, error: null }, NOW), { stale: false, line: "Updated just now" });
  assert.equal(freshness({ status: "live", refreshedAt: (NOW - 600) * 1000, error: null }, NOW).line, "Not updating: last update 10m ago");
  assert.equal(freshness({ status: "stale", refreshedAt: (NOW - 30) * 1000, error: "relay timeout" }, NOW).line,
    "Not updating: last update just now (relay timeout)");
});

test("a sent control is verified only by a later read, and pending always ends", () => {
  const marker = (sequence, epoch = "daemon") => ({ epoch, sequence });
  const stop = { action: "stop", phase: "sent", sentAt: 0, marker: marker(2) };
  const read = (sequence, paused) => ({ marker: marker(sequence), paused });
  assert.equal(verifyControl(stop, [read(1, true), read(2, true), { marker: marker(3, "other"), paused: true }], 500), "pending");
  assert.equal(verifyControl(stop, [read(3, true)], 500), "verified");
  const lag = [read(3, false), read(4, false)];
  assert.equal(verifyControl(stop, lag, VERIFY_MS - 1), "pending");
  assert.equal(verifyControl(stop, lag, VERIFY_MS), "unconfirmed");
  assert.equal(verifyControl(stop, [], VERIFY_MS), "unconfirmed");
  const unavailable = [read(3, null), read(4, null)];
  assert.equal(verifyControl(stop, unavailable, 8000), "pending");
  assert.equal(verifyControl(stop, unavailable, VERIFY_MS), "unavailable");
  assert.equal(verifyControl({ ...stop, action: "resume" }, lag, 25000), "verified");
});

test("pause control: confirm, sending, pending, unconfirmed, unavailable, paused, cooldown, guest, failure", () => {
  const stop = { action: "stop" };
  assert.deepEqual(pauseControl({ paused: null, nowSecs: NOW }), { button: "Pause all", status: "", tone: "normal" });
  assert.equal(pauseControl({ paused: null, phase: "confirm", nowSecs: NOW }).confirm, true);
  assert.equal(pauseControl({ paused: null, control: stop, phase: "sending", nowSecs: NOW }).status, "Sending the pause…");
  const pending = pauseControl({ paused: null, control: stop, phase: "pending", nowSecs: NOW });
  assert.deepEqual([pending.button, pending.status], [null, "Pause sent. Checking the thread…"], "no second press while pending");
  const lost = pauseControl({ paused: null, control: stop, phase: "unconfirmed", nowSecs: NOW });
  assert.deepEqual([lost.button, lost.tone], ["Pause all", "warning"]);
  assert.match(lost.status, /may still be running/);
  const blind = pauseControl({ paused: null, control: stop, phase: "unavailable", reason: "the thread has more than 499 messages", nowSecs: NOW });
  assert.equal(blind.tone, "warning");
  assert.match(blind.status, /can't be read here \(the thread has more than 499 messages\)/);
  assert.equal(pauseControl({ paused: { name: "Graham" }, control: stop, phase: "verified", nowSecs: NOW }).status, "Paused by Graham");
  assert.equal(pauseControl({ paused: { you: true, name: "Taylor" }, nowSecs: NOW }).status, "Paused by you");
  const cooling = pauseControl({ paused: { name: "Graham" }, lastResumeAt: NOW - 20, nowSecs: NOW });
  assert.deepEqual([cooling.disabled, cooling.status], [true, "Paused by Graham. You can resume again in 40 s."]);
  assert.equal(pauseControl({ paused: { name: "Graham" }, lastResumeAt: NOW - RESUME_COOLDOWN_SECS, nowSecs: NOW }).disabled, undefined);
  const guest = pauseControl({ paused: null, canPost: false, nowSecs: NOW });
  assert.equal(guest.button, null);
  assert.match(guest.status, /Guests can't pause/);
  assert.match(pauseControl({ paused: null, control: { action: "stop", message: "relay refused" }, phase: "failed", nowSecs: NOW }).status, /relay refused/);
});

test("pill status: one glance, most urgent first, with an accessible title", () => {
  const snapshot = { status: "live", refreshedAt: NOW * 1000, error: null };
  const model = (extra = {}, options = {}) => statusModel(thread(extra), { snapshot, viewer: taylor.pubkey, nowSecs: NOW, ...options });
  // Paseo cuts a pill label after about 14 characters; the title says it all.
  assert.deepEqual(pillStatus(model()), { label: "1 for you", icon: "MessageCircleQuestion", title: "In this thread: Tyr asks you" });
  assert.deepEqual(pillStatus(model({}, { viewer: graham.pubkey })), { label: "1 waiting", icon: "Hourglass", title: "In this thread: Tyr is waiting on Taylor" });
  assert.equal(pillStatus(model({ agents: [agent(0x11, "Loki", graham, "working")] })).title, "In this thread: 1 agent working; 3 people · 1 agent");
  assert.equal(pillStatus(model({ agents: [] })).label, "3 people");
  assert.deepEqual(pillStatus(model({ paused: graham })), { label: "Paused", icon: "CirclePause", title: "In this thread: paused by Graham" });
  assert.equal(pillStatus(model(), { phase: "pending", control: { action: "stop" } }).label, "Pausing…");
  assert.deepEqual(pillStatus(model(), { phase: "unconfirmed", control: { action: "resume" } }), { label: "Not confirmed", icon: "TriangleAlert", title: "In this thread: Resume not confirmed" });
  assert.equal(pillStatus(statusModel(null, { source: "unavailable", reason: "x", nowSecs: NOW })).label, "Unavailable");
  assert.equal(pillStatus(statusModel(null, { source: "loading", nowSecs: NOW })).label, "Loading…");
  assert.equal(pillStatus(model({}, { snapshot: { ...snapshot, status: "stale" } })).label, "Not updating");
  for (const [extra, options] of [[{}, {}], [{ paused: graham }, {}], [{ agents: [] }, {}]]) {
    assert.ok(Array.from(pillStatus(model(extra), options).label).length <= 14, "labels fit the pill");
  }
  // A quiet thread read on its own is as fresh as that read.
  const quiet = statusModel(thread(), { source: "thread", readAt: NOW * 1000, viewer: taylor.pubkey, nowSecs: NOW });
  assert.equal(quiet.fresh.stale, false);
  assert.match(quiet.fresh.line, /full thread history/);
});

test("resume help states the real semantics: running sessions only, held results first, refused work not replayed", () => {
  assert.match(PAUSE_HELP.resume, /only agents whose session is still running/);
  assert.match(PAUSE_HELP.resume, /not replayed/);
  assert.match(PAUSE_HELP.resume, /owner to mention it/);
});

test("status model: counts, meeting, who paused, and how many questions the viewer owes", () => {
  const snapshot = { status: "live", refreshedAt: NOW * 1000, error: null };
  const model = statusModel(thread({ paused: graham }), { snapshot, viewer: taylor.pubkey, nowSecs: NOW, canPost: true });
  assert.equal(model.counts, "3 people · 3 agents");
  assert.equal(model.meeting, true);
  assert.deepEqual([model.paused.name, model.paused.you], ["Graham", false]);
  assert.equal(model.owed, 1);
  assert.equal(statusModel(null, { source: "unavailable", nowSecs: NOW }).activity, "State unavailable");
});

test("synthetic session/load authorization does not reach bridge output or logs", async (t) => {
  const { spawnSync } = await import("node:child_process");
  const { mkdtemp, readFile, rm } = await import("node:fs/promises");
  const { fileURLToPath } = await import("node:url");
  const dir = await mkdtemp("/tmp/buzz-acp-check-");
  t.after(() => rm(dir, { recursive: true, force: true }));
  const log = dir + "/calls";
  const token = "synthetic-test-only-authorization";
  const mcpServers = [{ name: "mock", headers: [{ name: "Authorization", value: "Bearer " + token }] }];
  const requests = [
    { id: 1, method: "session/load", params: { sessionId: hex(1), mcpServers } },
    { id: 2, method: "session/prompt", params: { sessionId: hex(1), prompt: [{ type: "text", text: "synthetic-prompt-value" }] } },
  ];
  const fixture = fileURLToPath(new URL("./prototype/harness/fake-buzz.mjs", import.meta.url));
  const result = spawnSync(process.execPath, [fixture, "acp-bridge", "--threads", "synthetic-argument-value"], {
    input: requests.map((request) => JSON.stringify(request)).join("\n") + "\n",
    env: { HARNESS_LOG: log }, encoding: "utf8", timeout: 5000,
  });
  assert.equal(result.status, 0);
  const calls = await readFile(log, "utf8");
  assert.match(calls, /acp-prompt/);
  for (const value of [token, "synthetic-prompt-value", "synthetic-argument-value"]) {
    assert.equal((calls + result.stdout + result.stderr).includes(value), false);
  }
  const [replay, ...responses] = result.stdout.trim().split("\n").map((line) => JSON.parse(line));
  assert.match(calls, /plain-load/);
  assert.equal(replay.method, "session/update");
  assert.equal(replay.params.update.content.text, "Synthetic plain thread replay");
  assert.deepEqual(responses.map((message) => message.result), [{}, { stopReason: "end_turn" }]);
});
