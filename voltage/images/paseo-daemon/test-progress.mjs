// The reader rule of public workspaces (shared/progress.mjs) and the person
// colors (shared/colors.mjs). Each guard has a named test that fails when
// the guard is removed.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { PALETTE, colorIndex, isDarkTheme, personColor, sha256 } from "./channels/shared/colors.mjs";
import {
  FRESH_SECS, REASONS, agentEvidence, effectiveState, humanMembers, humanPause, isMeeting, isTagged, markedRoot, parseControl, parseSummary, pauseOf,
  publicOwners, rosterLine, speakerAnswers, summaryStatus, threadAgents,
} from "./channels/shared/progress.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const root = hex(10);
const now = 1_000_000;
const auth = ["auth", hex(900), "", "f".repeat(128)];
const summaryEvent = (id, agent, at, state = "working", extra = {}) => ({
  id: hex(id), pubkey: agent, kind: 9, created_at: at, content: `Step ${id}`,
  tags: [["h", channel], ["e", root, "", "reply"], auth, ["buzz-progress", "1", state, ""]], ...extra,
});

test("the agents panel's copy of the reader rule is the same file", async () => {
  const [channels, setup] = await Promise.all([
    readFile(new URL("./channels/shared/progress.mjs", import.meta.url), "utf8"),
    readFile(new URL("../../paseo-setup/server/progress.mjs", import.meta.url), "utf8"),
  ]);
  assert.equal(setup, channels, "copy channels/shared/progress.mjs to voltage/paseo-setup/server/progress.mjs");
});

test("tagged events are progress, control, approval and board events, valid or not", () => {
  for (const name of ["buzz-progress", "buzz-thread-control", "buzz-approval", "buzz-board"]) {
    assert.equal(isTagged({ tags: [[name]] }), true, name);
  }
  assert.equal(isTagged({ tags: [["e", root, "", "root"], ["p", hex(1)]] }), false);
  assert.equal(isTagged({}), false);
});

test("a summary parses by buzz_sdk::progress::parse, and anything else is malformed", () => {
  const good = parseSummary(summaryEvent(1, hex(2), now));
  assert.equal(good.type, "summary");
  assert.deepEqual([good.summary.state, good.summary.root, good.summary.channel, good.summary.workItem], ["working", root, channel, null]);
  assert.equal(parseSummary({ id: hex(1), pubkey: hex(2), kind: 9, tags: [], content: "x" }).type, "none");
  const tags = summaryEvent(1, hex(2), now).tags;
  const without = (name) => tags.filter((tag) => tag[0] !== name);
  for (const [why, change] of [
    ["two progress tags", { tags: [...tags, ["buzz-progress", "1", "working", ""]] }],
    ["short tag", { tags: [...without("buzz-progress"), ["buzz-progress", "1", "working"]] }],
    ["version", { tags: [...without("buzz-progress"), ["buzz-progress", "2", "working", ""]] }],
    ["state", { tags: [...without("buzz-progress"), ["buzz-progress", "1", "busy", ""]] }],
    ["work item with a space", { tags: [...without("buzz-progress"), ["buzz-progress", "1", "working", "a b"]] }],
    ["kind", { kind: 1 }],
    ["no channel", { tags: without("h") }],
    ["uppercase channel", { tags: [...without("h"), ["h", channel.toUpperCase()]] }],
    ["no root", { tags: without("e") }],
    ["two roots", { tags: [...tags, ["e", hex(11), "", "root"]] }],
    ["nested reply", { tags: [...without("e"), ["e", root, "", "root"], ["e", hex(11), "", "reply"]] }],
    ["unmarked e", { tags: [...without("e"), ["e", root, "", ""]] }],
    ["mention", { content: "ask @sam" }],
    ["nostr reference", { content: "see NOSTR:note1" }],
    ["code fence", { content: "```sh" }],
    ["too long", { content: "x".repeat(281) }],
    ["empty", { content: "  " }],
  ]) assert.equal(parseSummary(summaryEvent(1, hex(2), now, "working", change)).type, "malformed", why);
  assert.equal(parseSummary(summaryEvent(1, hex(2), now, "working", { tags: without("auth") })).type, "unattested");
  assert.equal(parseSummary(summaryEvent(1, hex(2), now, "working", { tags: [...tags, auth] })).type, "unattested");
});

test("ten-minute freshness: working counts only while at most 10 minutes old", () => {
  const at = (age, state = "working") => summaryStatus({ state, at: now - age }, now);
  assert.deepEqual(at(FRESH_SECS), { state: "working", reason: "" });
  assert.deepEqual(at(FRESH_SECS + 1), { state: "unknown", reason: REASONS.stale });
  // Dated too far in the future: not fresh evidence either.
  assert.deepEqual(at(-61), { state: "unknown", reason: REASONS.stale });
  assert.deepEqual(at(-60), { state: "working", reason: "" });
  // Other states show as reported at any age.
  assert.deepEqual(at(86_400, "needs-you"), { state: "needs-you", reason: "" });
});

test("stop wins a tie: a stop and a resume with the same created_at resolve to stop", () => {
  const control = (id, action, at, pubkey = hex(3)) => parseControl({
    id: hex(id), pubkey, kind: 9, created_at: at, content: `/${action}`,
    tags: [["h", channel], ["e", root, "", "root"], ["buzz-thread-control", "1", action]],
  });
  const stop = control(1, "stop", 500), resume = control(2, "resume", 500);
  assert.equal(pauseOf([stop, resume])?.id, stop.id);
  assert.equal(pauseOf([resume, stop])?.id, stop.id);
  assert.equal(pauseOf([stop, control(3, "resume", 501)]), null, "a newer resume resumes");
  assert.equal(pauseOf([control(3, "resume", 499), stop])?.id, stop.id);
  assert.equal(pauseOf([]), null);
  assert.equal(parseControl({ id: hex(4), pubkey: hex(3), kind: 9, tags: [["e", root, "", "root"], ["buzz-thread-control", "1", "halt"]] }), null);
});

test("the shared vectors: the panels decide the pause as buzz_sdk::thread_control::paused_by does", async () => {
  const url = new URL("../../../crates/buzz-sdk/src/thread_control_vectors.json", import.meta.url);
  const { cases } = JSON.parse(await readFile(url, "utf8"));
  assert.ok(cases.length >= 15);
  for (const { name, complete_from: completeFrom, controls, paused_by: want } of cases) {
    const parsed = controls.map(({ id, who, action, at }) => ({ action, root, pubkey: who, at, id: id.toString(16).padStart(64, "0") }));
    for (const order of [parsed, [...parsed].reverse()]) {
      const stop = pauseOf(order, completeFrom);
      assert.equal(stop === null ? null : parseInt(stop.id, 16), want, name);
    }
  }
});

test("resume limit: a person's devices and live gateway share one resume a minute; another member has their own", () => {
  const [avery, gateway, bea] = [70, 71, 72].map(hex);
  const humans = new Map([
    [avery, { pubkey: avery, name: "Avery" }], [gateway, { pubkey: avery, name: "Avery" }], [bea, { pubkey: bea, name: "Bea" }],
  ]);
  const control = (n, pubkey, action, at) => ({ action, root, pubkey, at, id: hex(700 + n) });
  const base = [control(1, bea, "stop", 100), control(2, avery, "resume", 110), control(3, bea, "stop", 120)];
  assert.equal(humanPause(base, humans)?.pubkey, bea, "a stop after a resume pauses");
  assert.equal(humanPause([...base, control(4, gateway, "resume", 130)], humans)?.pubkey, bea, "Avery's gateway shares her limit");
  assert.equal(humanPause([...base, control(4, avery, "resume", 169)], humans)?.pubkey, bea, "her second device, 59 s later");
  assert.equal(humanPause([...base, control(4, gateway, "resume", 170)], humans), null, "60 s later it counts");
  assert.equal(humanPause([...base, control(4, avery, "stop", 125), control(5, bea, "resume", 130)], humans), null, "Bea's own resume counts");
  // A read that is not complete back to a minute before the resume shows paused.
  assert.equal(humanPause([control(1, bea, "stop", 100), control(2, avery, "resume", 110)], humans, 52)?.pubkey, bea);
  assert.equal(humanPause([control(1, bea, "stop", 100), control(2, avery, "resume", 110)], humans, 51), null);
});

test("reader public check: a private owner's summary and an unattested summary never show a state", () => {
  const publicAgent = hex(20), privateAgent = hex(21), forged = hex(22), unchecked = hex(23), person = hex(24);
  const events = [
    summaryEvent(1, publicAgent, now - 30),
    summaryEvent(2, privateAgent, now - 30),
    // A key that signs a summary without a valid attestation (the CLI says not an agent).
    summaryEvent(3, forged, now - 30),
    summaryEvent(4, unchecked, now - 30),
    // A summary without any auth tag.
    summaryEvent(5, hex(25), now - 30, "working", { tags: summaryEvent(5, hex(25), now).tags.filter((tag) => tag[0] !== "auth") }),
    // A plain message whose auth tag the CLI rejects is a person's message.
    { id: hex(6), pubkey: person, kind: 9, created_at: now, content: "hi", tags: [["h", channel], ["e", root, "", "reply"], auth] },
  ];
  const evidence = agentEvidence(events, channel, () => root).get(root);
  const answers = new Map([[hex(1), { agent: true, owner: hex(30) }], [hex(2), { agent: true, owner: hex(31) }],
    [hex(3), { agent: false, owner: null }], [hex(6), { agent: false, owner: null }]]);
  const rows = threadAgents(evidence, { checked: (id) => answers.get(id), isPublic: (owner) => owner === hex(30), now });
  const byKey = Object.fromEntries(rows.map((row) => [row.pubkey, [row.state, row.reason, row.source]]));
  assert.deepEqual(byKey, {
    [publicAgent]: ["working", "", "summary"],
    [privateAgent]: ["private", REASONS.private, null],
    [forged]: ["unknown", REASONS.unverified, null],
    [hex(25)]: ["unknown", REASONS.unverified, null],
  });
  assert.ok(!(unchecked in byKey), "an agent not checked yet is left out, never shown as working");
  assert.ok(!(person in byKey));
});

test("the newest summary of an agent decides, and an attested message alone shows no fresh progress", () => {
  const agent = hex(20);
  const evidence = agentEvidence([
    summaryEvent(2, agent, now - 10, "stopped"), summaryEvent(1, agent, now - 10, "working"),
    { id: hex(3), pubkey: hex(21), kind: 9, created_at: now, content: "done", tags: [["h", channel], ["e", root, "", "reply"], auth] },
  ], channel, () => root).get(root);
  const answers = new Map([[hex(2), { agent: true, owner: hex(30) }], [hex(3), { agent: true, owner: hex(30) }]]);
  const rows = threadAgents(evidence, { checked: (id) => answers.get(id), isPublic: () => true, now });
  assert.deepEqual(rows.map((row) => [row.pubkey, row.state]), [[agent, "stopped"], [hex(21), "unknown"]]);
  assert.equal(rows[0].summaryId, hex(2));
  assert.equal(rows[1].reason, REASONS.stale);
});

test("marker fails closed: workspace activity output counts public only for one exact true entry", () => {
  const owners = [hex(30), hex(31)];
  const read = (output) => Object.fromEntries(publicOwners(output, channel, owners));
  assert.deepEqual(read({ channel, owners: [{ owner: hex(30), public: true }, { owner: hex(31), public: false }] }),
    { [hex(30)]: true, [hex(31)]: false });
  for (const [why, output] of [
    ["a failed read", null],
    ["another channel", { channel: "00000000-0000-4000-8000-000000000000", owners: [{ owner: hex(30), public: true }] }],
    ["no owners list", { channel }],
    ["a string true", { channel, owners: [{ owner: hex(30), public: "true" }] }],
    ["two entries that disagree", { channel, owners: [{ owner: hex(30), public: true }, { owner: hex(30), public: false }] }],
    ["two public entries", { channel, owners: [{ owner: hex(30), public: true }, { owner: hex(30), public: true }] }],
    ["a missing owner", { channel, owners: [] }],
  ]) assert.deepEqual(read(output), {}, why);
});

test("speaker answers: only a well-formed agent row with an owner is an agent", () => {
  const answers = speakerAnswers([
    { id: hex(1), agent: true, owner: hex(30) }, { id: hex(2), agent: true }, { id: hex(3), agent: "yes", owner: hex(30) },
    { id: "bad", agent: true, owner: hex(30) }, { id: hex(4), agent: false },
  ]);
  assert.deepEqual(Object.fromEntries(answers), {
    [hex(1)]: { agent: true, owner: hex(30) }, [hex(2)]: { agent: false, owner: null }, [hex(4)]: { agent: false, owner: null },
  });
  assert.equal(speakerAnswers("oops").size, 0);
});

test("render-time freshness: a working row 601 s old shows unknown in the roster", () => {
  // The snapshot said working when it was built; the views check the age again now.
  const sam = { pubkey: hex(30), name: "Sam" };
  const row = { pubkey: hex(1), name: "Scout", owner: sam, state: "working", reason: "", source: "summary", at: now - 601, text: "Bisecting" };
  assert.equal(rosterLine([row], now), "Sam: Scout unknown: no fresh progress");
  assert.deepEqual(effectiveState(row, now), { state: "unknown", reason: REASONS.stale });
  assert.equal(rosterLine([{ ...row, at: now - 600 }], now), "Sam: Scout working");
});

test("paused roster: a paused thread shows no agent working", () => {
  const sam = { pubkey: hex(30), name: "Sam" };
  const working = { pubkey: hex(1), name: "Scout", owner: sam, state: "working", reason: "", source: "summary", at: now - 30, text: "" };
  const waiting = { ...working, pubkey: hex(2), name: "Probe", state: "needs-you" };
  assert.equal(rosterLine([working, waiting], now, true), "Sam: Scout paused, Probe waiting on a decision");
  assert.equal(rosterLine([working], now, false), "Sam: Scout working");
});

test("human test: only a direct community member on the roster, not a bot and not an agent, is human", () => {
  const [person, agent, bare, botRole, outsider, gateway, self, stranger] = [40, 41, 42, 43, 44, 45, 46, 47].map(hex);
  const output = {
    community_known: true,
    channels: [{ channel_id: channel, members: [
      { pubkey: person, role: "member" }, { pubkey: agent, role: "member" }, { pubkey: bare, role: "member" },
      { pubkey: botRole, role: "bot" }, { pubkey: outsider, role: "admin" }, { pubkey: gateway, role: "member" }, { pubkey: self, role: "owner" },
    ] }],
    identities: [
      { pubkey: person, class: "person", community: true },
      // An agent whose profile carries an attestation, and one its owner lists: the CLI classes both as agents.
      { pubkey: agent, class: "agent", owner: hex(30), community: true },
      { pubkey: bare, class: "own_agent", owner: hex(30), community: true },
      { pubkey: botRole, class: "person", community: true },
      { pubkey: outsider, class: "person" },
      { pubkey: gateway, class: "gateway", owner: person, bound: true, community: true },
      { pubkey: self, class: "self", community: true },
      { pubkey: stranger, class: "person", community: true },
    ],
  };
  assert.deepEqual([...humanMembers(output, channel).keys()].sort(), [person, self]);
  for (const [why, broken] of [
    ["a failed read", null],
    ["no community list", { ...output, community_known: false }],
    ["another channel", { ...output, channels: [{ ...output.channels[0], channel_id: "00000000-0000-4000-8000-000000000000" }] }],
    ["an unknown roster", { ...output, channels: [{ channel_id: channel, members: null }] }],
    ["no identities", { ...output, identities: undefined }],
  ]) assert.equal(humanMembers(broken, channel).size, 0, why);
  const twice = { ...output, identities: [...output.identities, { pubkey: person, class: "agent", community: true }] };
  assert.ok(!humanMembers(twice, channel).has(person), "a key listed twice is not human");
});

test("human test: a live gateway counts as its owner, the same on the owner's hosted daemon and on anyone else's", () => {
  const [avery, gateway, bea, eve, eveGateway] = [50, 51, 52, 53, 54].map(hex);
  const members = [
    { pubkey: avery, role: "admin" }, { pubkey: gateway, role: "member" }, { pubkey: bea, role: "member" },
    { pubkey: eve, role: "bot" }, { pubkey: eveGateway, role: "member" },
  ];
  // What `channel-members show` reports on Avery's hosted daemon (read with
  // the gateway key) and on Bea's daemon. The CLI classes the gateway alike on both.
  const view = (self, live) => ({
    community_known: true,
    channels: [{ channel_id: channel, members }],
    identities: [
      { pubkey: avery, class: avery === self ? "self" : "person", name: "Avery", community: true },
      { pubkey: gateway, class: "gateway", name: "Avery (hosted)", owner: avery, live, bound: true, community: true },
      { pubkey: bea, class: bea === self ? "self" : "person", name: "Bea", community: true },
      // Eve holds the bot role, so her live gateway counts as nobody.
      { pubkey: eve, class: "person", name: "Eve", community: true },
      { pubkey: eveGateway, class: "gateway", owner: eve, live: true, bound: true, community: true },
    ],
  });
  const control = (n, pubkey, action, at) => ({ action, root, pubkey, at, id: hex(600 + n) });
  const pauses = (controls, live) => [gateway, bea].map((self) => humanPause(controls, humanMembers(view(self, live), channel)));
  const cases = [
    ["the gateway stops", true, [control(1, gateway, "stop", 10)], { pubkey: avery, name: "Avery", signer: gateway }],
    ["Bea stops", true, [control(1, bea, "stop", 10)], { pubkey: bea, name: "Bea", signer: bea }],
    ["Bea stops, then the gateway resumes", true, [control(1, bea, "stop", 10), control(2, gateway, "resume", 11)], null],
    ["a stale or revoked gateway stops", false, [control(1, gateway, "stop", 10)], null],
    ["Bea stops, then a stale gateway resumes", false, [control(1, bea, "stop", 10), control(2, gateway, "resume", 11)], { pubkey: bea, name: "Bea", signer: bea }],
    ["a bot-role owner's gateway stops", true, [control(1, eveGateway, "stop", 10)], null],
  ];
  for (const [why, live, controls, expected] of cases) {
    const [hosted, beas] = pauses(controls, live);
    const pick = (stop) => stop && { pubkey: stop.pubkey, name: stop.name, signer: stop.signer };
    assert.deepEqual(pick(hosted), expected, `${why}: Avery's hosted daemon`);
    assert.deepEqual(pick(beas), expected, `${why}: Bea's daemon`);
  }
  // A gateway whose owner is missing, not a community member, or off the roster counts as nobody.
  for (const [why, change] of [
    ["no owner", (identity) => identity.pubkey === gateway ? { ...identity, owner: undefined } : identity],
    ["owner outside the community", (identity) => identity.pubkey === avery ? { ...identity, community: undefined } : identity],
    ["owner is an agent", (identity) => identity.pubkey === avery ? { ...identity, class: "agent" } : identity],
  ]) {
    const output = view(bea, true);
    assert.ok(!humanMembers({ ...output, identities: output.identities.map(change) }, channel).has(gateway), why);
  }
  // Avery's own laptop daemon reads as Avery: the gateway is `own_gateway`
  // and still counts as Avery, so this reader agrees with the others.
  const laptop = view(avery, true);
  laptop.identities = laptop.identities.map((identity) => identity.pubkey === gateway ? { ...identity, class: "own_gateway" } : identity);
  const own = humanPause([control(1, gateway, "stop", 10)], humanMembers(laptop, channel));
  assert.deepEqual(own && { pubkey: own.pubkey, name: own.name }, { pubkey: avery, name: "Avery" }, "Avery's own daemon");
  // #412 review B1: Mallory signs a head naming Bea's own key. The CLI
  // classes Bea as an unbound gateway on other daemons; she still counts as
  // herself, on every daemon.
  const named = view(avery, true);
  named.identities = named.identities.map((identity) => identity.pubkey === bea ? { ...identity, class: "gateway", owner: eve, live: false, bound: false } : identity);
  const beaStop = humanPause([control(1, bea, "stop", 10)], humanMembers(named, channel));
  assert.deepEqual(beaStop && { pubkey: beaStop.pubkey, name: beaStop.name }, { pubkey: bea, name: "Bea" }, "a head naming a person changes nothing");
  const offRoster = { ...view(bea, true), channels: [{ channel_id: channel, members: members.filter((m) => m.pubkey !== avery) }] };
  assert.ok(!humanMembers(offRoster, channel).has(gateway), "owner off the roster");
  const gatewayOff = { ...view(bea, true), channels: [{ channel_id: channel, members: members.filter((m) => m.pubkey !== gateway) }] };
  assert.ok(!humanMembers(gatewayOff, channel).has(gateway), "gateway off the roster");
});

test("markedRoot: one e tag marked reply or root, else null", () => {
  const event = (tags) => ({ tags });
  assert.equal(markedRoot(event([["e", root.toUpperCase(), "", "reply"]])), root);
  assert.equal(markedRoot(event([["e", root, "", "mention"]])), null);
  assert.equal(markedRoot(event([["e", root, "", "root"], ["e", root, "", "reply"]])), null);
  assert.equal(markedRoot(event([["e", "nothex", "", "root"]])), null);
});

test("meeting and roster line", () => {
  const row = (name, owner, state) => ({ pubkey: hex(name.length), name, owner, state, reason: state === "unknown" ? REASONS.stale : "" });
  const avery = { pubkey: hex(30), name: "Avery" }, sam = { pubkey: hex(31), name: "Sam" };
  const agents = [row("Atlas", avery, "private"), row("Scout", sam, "needs-you"), row("Probe", sam, "stopped")];
  assert.equal(rosterLine(agents), "Avery: Atlas private · Sam: Scout waiting on a decision, Probe idle");
  assert.equal(isMeeting(agents), true);
  assert.equal(isMeeting(agents.slice(1)), false);
  assert.equal(isMeeting([row("X", null, "unknown"), row("Atlas", avery, "private")]), false, "an unverified agent has no owner");
});

test("person colors: first SHA-256 byte of the key modulo 12, one shade per theme", () => {
  for (let n = 0; n < 50; n++) {
    const bytes = createHash("sha256").update(String(n)).digest();
    assert.equal(colorIndex(bytes.toString("hex")), createHash("sha256").update(bytes).digest()[0] % 12);
  }
  for (const size of [0, 55, 56, 64, 129]) {
    const bytes = Buffer.alloc(size, 7);
    assert.equal(Buffer.from(sha256(bytes)).toString("hex"), createHash("sha256").update(bytes).digest("hex"));
  }
  assert.equal(PALETTE.length, 12);
  assert.equal(colorIndex("not a key"), null);
  assert.equal(isDarkTheme({ foreground: "#fafafa" }), true);
  assert.equal(isDarkTheme({ foreground: "#111111" }), false);
  const key = hex(30), index = colorIndex(key);
  assert.equal(personColor(key, { foreground: "#111111" }), PALETTE[index].light);
  assert.equal(personColor(key, { foreground: "#fafafa" }), PALETTE[index].dark);
  assert.equal(personColor("x", { foreground: "#111111" }), "#111111");
});
