import assert from "node:assert/strict";
import { mkdtemp, realpath, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { createFailure, validWorkspaceName } from "./channels/server/workspace-create.mjs";
import { HISTORY_SECS, MAX_OLDER, WINDOW_SECS, createActivity, splitWindow, summarize, threadRoot } from "./channels/server/activity.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const owner = hex(1), alice = hex(2), bob = hex(3), bobAgent = hex(4);
const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const root = hex(10);

// Thread roots follow buzz_core::nip10: only a reply marker makes a reply, and the last marker of each type counts.
for (const [tags, expected] of [
  [[], hex(11)],
  [[["e", root, "", "root"]], hex(11)],
  [[["e", root, "", "reply"]], root],
  [[["e", root, "", "root"], ["e", hex(12), "", "reply"]], root],
  [[["e", hex(12), "", "root"], ["e", root, "", "root"], ["e", hex(13), "", "reply"]], root],
  [[["e", root.toUpperCase(), "", "root"], ["e", hex(13), "", "reply"]], root],
  [[["e", root.toUpperCase(), "", "reply"]], root],
  [[["e", "not-hex", "", "root"], ["e", "not-hex", "", "reply"]], hex(11)],
  [[["e", root, ""], ["e", root]], hex(11)],
]) assert.equal(threadRoot({ id: hex(11), tags }), expected);

// Threads group by root, newest activity first, with the last speaker's preview.
const events = [
  { id: root, pubkey: alice, created_at: 100, content: "Login fails on staging", tags: [] },
  { id: hex(20), pubkey: bob, created_at: 200, content: "I see it too", tags: [["e", root, "", "root"], ["e", root, "", "reply"]] },
  { id: hex(21), pubkey: bobAgent, created_at: 300, content: "Found it:\n  the  token   expired", tags: [["e", root, "", "root"], ["e", hex(20), "", "reply"]] },
  { id: hex(22), pubkey: owner, created_at: 250, content: "Separate question", tags: [] },
  { id: "bad", pubkey: owner, created_at: 999, content: "ignored", tags: [] },
];
const names = { [alice]: "Alice", [bob]: "Bob", [bobAgent]: "Bob's agent", [owner]: "Taylor" };
const summary = summarize(events, (key) => names[key]);
assert.deepEqual(summary.threads.map((thread) => [thread.root, thread.messages, thread.lastAuthor, thread.lastPreview]), [
  [root, 3, "Bob's agent", "Found it: the token expired"],
  [hex(22), 1, "Taylor", "Separate question"],
]);
assert.deepEqual(new Set(summary.people), new Set(["Alice", "Bob", "Bob's agent", "Taylor"]));
assert.equal(summary.threads[0].rootPreview, "Login fails on staging");
assert.deepEqual(summary.threads[0].recentReplies.map(({ author, preview }) => [author.name, preview]), [
  ["Bob's agent", "Found it: the token expired"], ["Bob", "I see it too"],
]);
assert.deepEqual(summary.threads[1].recentReplies, []);
assert.equal(summary.threads[0].workspace, null);
// A card's time comes from these relay event times: the root's, and the newest reply's.
assert.deepEqual(summary.threads.map((thread) => [thread.startedAt, thread.lastReplyAt, thread.lastAt]), [[100, 300, 300], [250, null, 250]]);
{
  // A reply without text still counts, and a root older than the window leaves no start time.
  const late = summarize([
    { id: hex(23), pubkey: bob, created_at: 500, content: "", tags: [["e", hex(24), "", "root"], ["e", hex(24), "", "reply"]] },
    { id: hex(25), pubkey: alice, created_at: 450, content: "Earlier", tags: [["e", hex(24), "", "reply"]] },
  ], (key) => names[key]);
  assert.deepEqual(late.threads.map((thread) => [thread.root, thread.startedAt, thread.lastReplyAt]), [[hex(24), null, 500]]);
  assert.deepEqual(late.threads[0].recentReplies.map((reply) => reply.id), [hex(25)], "the reply without text is not shown");
}

// A root names its workspace only when a trusted key, the owner's or the
// gateway's, signed it; a tag on a reply or on someone else's root names none.
{
  const gateway = hex(5);
  const tagged = (id, pubkey, extra = []) => ({ id, pubkey, kind: 9, created_at: 400, content: "Work", tags: [["paseo-workspace", "payments-web"], ...extra] });
  const named = summarize([
    tagged(hex(30), owner), tagged(hex(31), gateway), tagged(hex(32), alice),
    { id: hex(33), pubkey: gateway, kind: 9, created_at: 401, content: "Reply", tags: [["e", hex(32), "", "reply"], ["paseo-workspace", "payments-web"]] },
  ], (key) => names[key] ?? key, new Set([owner, gateway]));
  assert.deepEqual(Object.fromEntries(named.threads.map((thread) => [thread.root, thread.workspace])), {
    [hex(30)]: "payments-web", [hex(31)]: "payments-web", [hex(32)]: null,
  });
}

// The poller reads through the buzz CLI, keeps the last good data on failure, and stops with no subscribers.
let failMessages = false;
// The owner's role in the channel roster, or null for a failed roster read.
let ownerRole = "member";
const calls = [];
const exec = async (command, args) => {
  calls.push(args.join(" "));
  assert.equal(command, "buzz");
  if (args[0] === "paseo") return { code: 0, stdout: JSON.stringify([{ directory: "payments", channel, name: "payments" }]) };
  if (args.includes("channels")) {
    assert.deepEqual(args, ["--format", "json", "channels", "members", "--channel", channel]);
    return ownerRole === null ? { code: 2, stdout: "" } : { code: 0, stdout: JSON.stringify([{ pubkey: owner, role: ownerRole }, { pubkey: alice, role: "guest" }]) };
  }
  if (args.includes("messages")) return failMessages ? { code: 2, stdout: "" } : { code: 0, stdout: JSON.stringify(events) };
  if (args.includes("users")) {
    const key = args[args.length - 1];
    return key === bob ? { code: 3, stdout: "" } : { code: 0, stdout: JSON.stringify([{ display_name: names[key] }]) };
  }
  throw new Error(`unexpected ${args.join(" ")}`);
};
// Paseo lists a workspace under the resolved home, so a home reached by a symlink is resolved.
const realHome = await mkdtemp(path.join(tmpdir(), "channels-home-"));
const home = `${realHome}-link`;
await symlink(realHome, home);
const feed = createActivity({ owner, exec, now: () => 1_000_000, refreshMs: 60_000, home });
const seen = [];
const stop = feed.subscribe((snapshot) => seen.push(snapshot));
assert.equal(seen[0].status, "stale");
// Every snapshot names the owner it is for, so a client routes to the inbox only what waits on them.
assert.equal(seen[0].viewer, owner);
await feed.refresh();
const live = feed.current();
assert.equal(live.status, "live");
assert.equal(live.viewer, owner);
assert.equal(live.channels[0].canPost, true);
// A guest owner cannot post; an unreadable roster leaves it unknown, never false.
ownerRole = "guest";
await feed.refresh();
assert.equal(feed.current().channels[0].canPost, false);
ownerRole = null;
await feed.refresh();
assert.equal("canPost" in feed.current().channels[0], false);
ownerRole = "member";
await feed.refresh();
assert.equal(createActivity({ owner: owner.toUpperCase(), exec }).current().viewer, owner);
assert.equal(createActivity({ owner: "", exec }).current().viewer, null);
assert.equal(live.channels[0].directory, "payments");
assert.equal(live.channels[0].path, path.join(await realpath(realHome), "workspaces", "payments"));
assert.equal(live.channels[0].threads.length, 2);
assert.ok(live.channels[0].people.includes("Alice"));
assert.ok(live.channels[0].people.includes(`${bob.slice(0, 8)}…`), "a failed name lookup falls back to a pubkey prefix");
// One read reaches back seven days, with the same limit, for threads that went quiet.
assert.ok(calls.some((call) => call === `--format json messages get --channel ${channel} --since ${1000 - 7 * 86400} --limit 200`));
assert.deepEqual(live.channels[0].older, [], "nothing went quiet");
assert.equal(live.channels[0].slug, undefined, "a workspace list without a slug passes none on");

failMessages = true;
await feed.refresh();
const stale = feed.current();
assert.equal(stale.status, "stale");
assert.match(stale.error, /message read failed for payments/);
assert.deepEqual(stale.channels, live.channels, "a failed refresh keeps the last good channels");

stop();
failMessages = false;
await feed.refresh();
const count = calls.length;
await new Promise((resolve) => setTimeout(resolve, 20));
assert.equal(calls.length, count, "no polling without subscribers");
await feed.close();

// The window's summary is exactly what a read of the window alone gives; the
// longer read adds only threads whose newest message left the window.
{
  const nowSecs = 30 * 86400, since = nowSecs - WINDOW_SECS;
  assert.equal(HISTORY_SECS, 7 * WINDOW_SECS);
  const message = (id, at, rootId = null) => ({ id: hex(id), pubkey: alice, kind: 9, created_at: at, content: `m${id}`,
    tags: rootId ? [["e", hex(rootId), "", "root"], ["e", hex(rootId), "", "reply"]] : [] });
  const read = [
    message(50, nowSecs - 3600),                                         // a new thread
    message(51, nowSecs - 30 * 3600), message(52, nowSecs - 7200, 51),   // a reply in the window to an older root
    message(53, nowSecs - 3 * 86400), message(54, nowSecs - 2 * 86400, 53), // quiet for two days
    message(55, nowSecs - 6 * 86400),                                    // quiet for six days
  ];
  const nameOf = (key) => names[key] ?? key;
  const monday = message(56, nowSecs - 29 * 3600, 51);
  monday.tags.push(["p", owner]);
  const history = splitWindow([...read, monday], since, nameOf, new Set(), owner, 0);
  assert.equal(history.threads[1].viewerMentioned, true, "old mention survives a newer reply");
  assert.equal(history.threads[0].viewerMentioned, false);
  assert.equal(splitWindow(read, since, nameOf, new Set(), owner, nowSecs).threads[0].viewerMentioned, undefined);
  const split = splitWindow(read, since, nameOf, new Set());
  assert.deepEqual({ threads: split.threads, people: split.people },
    summarize(read.filter((event) => event.created_at >= since), nameOf, new Set()), "the window as a read of the window alone gives it");
  assert.deepEqual(split.threads.map((thread) => [thread.root, thread.messages, thread.startedAt]), [[hex(50), 1, nowSecs - 3600], [hex(51), 1, null]]);
  assert.deepEqual(split.older.map((thread) => [thread.root, thread.startedAt, thread.lastReplyAt, thread.lastAt]), [
    [hex(53), nowSecs - 3 * 86400, nowSecs - 2 * 86400, nowSecs - 2 * 86400], [hex(55), nowSecs - 6 * 86400, null, nowSecs - 6 * 86400],
  ]);
  const many = Array.from({ length: MAX_OLDER + 5 }, (_, index) => message(100 + index, since - 1 - index));
  const kept = splitWindow(many, since, nameOf, new Set()).older;
  assert.deepEqual([kept.length, kept[0].root, kept.at(-1).root], [MAX_OLDER, hex(100), hex(100 + MAX_OLDER - 1)], "the newest quiet threads are kept");
}

// A channel teammates shared reaches the feed with the CLI's own can_post, so
// a guest whose channel is only in shared[] is offered no reply.
{
  const mine = "7a1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e", theirs = "8b2d2c3f-4e5b-4c6d-9eaf-1a2b3c4d5e6f";
  const sharedExec = async (command, args) => {
    if (args[0] === "paseo") {
      assert.ok(args.includes("--with-shared"), "the feed asks for shared channels");
      return { code: 0, stdout: JSON.stringify({
        workspaces: [{ directory: "payments", channel: mine, name: "payments" }],
        shared: [{ channel: theirs, name: "ops", directory: `@${theirs}`, can_post: false }, { channel: mine, name: "dup", directory: `@${mine}`, can_post: false }],
      }) };
    }
    if (args.includes("channels")) return { code: 0, stdout: JSON.stringify([{ pubkey: owner, role: "member" }]) };
    if (args.includes("messages")) return { code: 0, stdout: JSON.stringify(events) };
    if (args.includes("users")) return { code: 0, stdout: "[]" };
    throw new Error(`unexpected ${args.join(" ")}`);
  };
  const sharedFeed = createActivity({ owner, exec: sharedExec, now: () => 1_000_000, home });
  await sharedFeed.refresh();
  const byChannel = Object.fromEntries(sharedFeed.current().channels.map((entry) => [entry.channel, entry]));
  assert.deepEqual(Object.keys(byChannel).sort(), [mine, theirs].sort(), "an owned channel is not listed twice");
  assert.equal(byChannel[theirs].canPost, false, "can_post false reaches the feed the inbox reads");
  assert.equal(byChannel[theirs].name, "ops");
  assert.equal(byChannel[mine].canPost, true);
  assert.equal(byChannel[theirs].threads.length, 2);
  await sharedFeed.close();
}

// An older CLI rejects --with-shared with exit 1 and a JSON user_error; the
// feed then reads the owned list alone. Any other failure still fails the read.
{
  const mine = "7a1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
  const usage = JSON.stringify({ error: "user_error", message: "error: unexpected argument '--with-shared' found\n\nUsage: buzz paseo workspace list [OPTIONS]\n", retryable: false });
  let refuse = usage;
  const lists = [];
  const oldExec = async (command, args) => {
    if (args[0] === "paseo") {
      lists.push(args.join(" "));
      if (args.includes("--with-shared")) return { code: 1, stdout: "", stderr: `${refuse}\n` };
      return { code: 0, stdout: JSON.stringify([{ directory: "payments", channel: mine, name: "payments" }]) };
    }
    if (args.includes("channels")) return { code: 0, stdout: JSON.stringify([{ pubkey: owner, role: "member" }]) };
    if (args.includes("messages")) return { code: 0, stdout: JSON.stringify(events) };
    if (args.includes("users")) return { code: 0, stdout: "[]" };
    throw new Error(`unexpected ${args.join(" ")}`);
  };
  const oldFeed = createActivity({ owner, exec: oldExec, now: () => 1_000_000, home });
  await oldFeed.refresh();
  assert.deepEqual(oldFeed.current().channels.map((entry) => entry.channel), [mine], "the owned list still loads");
  assert.equal(lists.length, 2, "the flag call, then the owned-only call");
  refuse = JSON.stringify({ error: "user_error", message: "relay unavailable", retryable: true });
  lists.length = 0;
  await oldFeed.refresh();
  assert.equal(lists.length, 1, "another failure does not fall back");
  await oldFeed.close();
}

// The feed trusts the gateway's roots once its profile read succeeds, and
// passes each workspace's slug on.
{
  const gateway = hex(5);
  let profileFails = true;
  const gatewayRoot = { id: hex(40), pubkey: gateway, kind: 9, created_at: 900, content: "Started in Paseo", tags: [["paseo-workspace", "payments"]] };
  const feedExec = async (command, args) => {
    const line = args.join(" ");
    if (args[0] === "paseo") return { code: 0, stdout: JSON.stringify([{ slug: "payments", directory: "payments", channel, name: "payments" }]) };
    if (line === "--format compact users get") return profileFails ? { code: 2, stdout: "" } : { code: 0, stdout: JSON.stringify([{ pubkey: gateway }]) };
    if (args.includes("messages")) return { code: 0, stdout: JSON.stringify([gatewayRoot]) };
    if (args.includes("users")) return { code: 0, stdout: "[]" };
    throw new Error(`unexpected ${line}`);
  };
  const trusting = createActivity({ owner, exec: feedExec, now: () => 1_000_000, home });
  await trusting.refresh();
  assert.equal(trusting.current().channels[0].slug, "payments");
  assert.equal(trusting.current().channels[0].threads[0].workspace, null, "an unknown gateway is not trusted");
  profileFails = false;
  await trusting.refresh();
  assert.equal(trusting.current().channels[0].threads[0].workspace, "payments", "a failed read is retried");
  await trusting.close();
  // A gateway whose profile appears after the first refresh is trusted then.
  let profiles = [];
  const later = createActivity({ owner, exec: async (command, args) => (args.join(" ") === "--format compact users get"
    ? { code: 0, stdout: JSON.stringify(profiles) } : feedExec(command, args)), now: () => 1_000_000, home });
  await later.refresh();
  assert.equal(later.current().channels[0].threads[0].workspace, null);
  profiles = [{ pubkey: gateway }];
  await later.refresh();
  assert.equal(later.current().channels[0].threads[0].workspace, "payments", "an empty profile read is not kept");
  await later.close();
  // A thread whose root is older than the window gets the workspace its
  // root names, read once; a failed read is retried; a stranger's root names none.
  const oldRoot = hex(50), strangerRoot = hex(51);
  const replyTo = (rootId, id) => ({ id, pubkey: alice, kind: 9, created_at: 990, content: "Still on it", tags: [["e", rootId, "", "root"], ["e", rootId, "", "reply"]] });
  const rootReads = [];
  let rootFails = true;
  const oldExec = async (command, args) => {
    const line = args.join(" ");
    if (line === "--format compact users get") return { code: 0, stdout: JSON.stringify([{ pubkey: gateway }]) };
    if (line.startsWith("--format json messages thread")) {
      const event = args[args.indexOf("--event") + 1];
      rootReads.push(event);
      if (rootFails) return { code: 2, stdout: "" };
      const signer = event === oldRoot ? gateway : alice;
      return { code: 0, stdout: JSON.stringify([{ id: event, pubkey: signer, kind: 9, created_at: 1, content: event === strangerRoot ? "[order-up-worker run=sample]" : "Old", tags: [["h", channel], ["paseo-workspace", "payments"]] }]) };
    }
    if (args.includes("messages")) return { code: 0, stdout: JSON.stringify([replyTo(oldRoot, hex(52)), replyTo(strangerRoot, hex(53))]) };
    return feedExec(command, args);
  };
  const old = createActivity({ owner, exec: oldExec, now: () => 1_000_000, home });
  const workspaceOf = (rootId) => old.current().channels[0].threads.find((entry) => entry.root === rootId).workspace;
  await old.refresh();
  assert.deepEqual([workspaceOf(oldRoot), workspaceOf(strangerRoot)], [null, null]);
  rootFails = false;
  await old.refresh();
  assert.deepEqual([workspaceOf(oldRoot), workspaceOf(strangerRoot)], ["payments", null]);
  await old.refresh();
  assert.equal(rootReads.length, 4, "each root is read until it succeeds, then remembered");
  assert.deepEqual(old.current().channels[0].threads.map((entry) => entry.workspaceKnown), [true, true]);
  assert.equal(old.current().channels[0].threads.find(t => t.root === strangerRoot).openable, false);
  await old.close();
  // Roots that keep failing do not hold the read budget: a root never read
  // goes first on the next refresh. Until its read succeeds, a root's
  // workspace is unknown.
  {
    const failing = Array.from({ length: 8 }, (_, n) => hex(60 + n));
    const readable = hex(70);
    const reads = [];
    const busyExec = async (command, args) => {
      const line = args.join(" ");
      if (line.startsWith("--format json messages thread")) {
        const event = args[args.indexOf("--event") + 1];
        reads.push(event);
        if (event !== readable) return { code: 0, stdout: "[]" };
        return { code: 0, stdout: JSON.stringify([{ id: event, pubkey: gateway, kind: 9, created_at: 1, content: "Old", tags: [["h", channel], ["paseo-workspace", "payments"]] }]) };
      }
      if (args.includes("messages")) {
        // The failing roots have the newest replies, so they come first.
        return { code: 0, stdout: JSON.stringify([replyTo(readable, hex(80)), ...failing.map((rootId, n) => ({ ...replyTo(rootId, hex(81 + n)), created_at: 991 + n }))]) };
      }
      return oldExec(command, args);
    };
    const busy = createActivity({ owner, exec: busyExec, now: () => 1_000_000, home });
    const known = (rootId) => busy.current().channels[0].threads.find((entry) => entry.root === rootId);
    await busy.refresh();
    assert.deepEqual(reads, failing.slice().reverse(), "the newest eight roots are read first");
    assert.deepEqual([known(readable).workspaceKnown, known(readable).workspace], [false, null]);
    reads.length = 0;
    await busy.refresh();
    assert.equal(reads[0], readable, "a root never read goes before roots that failed");
    assert.equal(reads.length, 8);
    assert.deepEqual([known(readable).workspaceKnown, known(readable).workspace], [true, "payments"]);
    assert.equal(known(failing[0]).workspaceKnown, false);
    await busy.close();
    // Failed reads in many channels do not reset each other's turn: with 22
    // channels of 24 failing roots each (more than the roots remembered),
    // each channel's readable root is read on the fourth refresh.
    {
      const ids = Array.from({ length: 22 }, (_, n) => `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`);
      const rootOf = (c, n) => hex(1000 + c * 100 + n);
      const manyExec = async (command, args) => {
        const line = args.join(" ");
        if (args[0] === "paseo") return { code: 0, stdout: JSON.stringify(ids.map((id, c) => ({ slug: `w${c}`, directory: `w${c}`, channel: id, name: `w${c}` }))) };
        const id = args[args.indexOf("--channel") + 1];
        const c = ids.indexOf(id);
        if (line.startsWith("--format json messages thread")) {
          const event = args[args.indexOf("--event") + 1];
          if (event !== rootOf(c, 99)) return { code: 0, stdout: "[]" };
          return { code: 0, stdout: JSON.stringify([{ id: event, pubkey: gateway, kind: 9, created_at: 1, content: "Old", tags: [["h", id], ["paseo-workspace", `w${c}`]] }]) };
        }
        if (args.includes("messages")) {
          const failingReplies = Array.from({ length: 24 }, (_, n) => ({ ...replyTo(rootOf(c, n), hex(5000 + c * 100 + n)), created_at: 991 + n }));
          return { code: 0, stdout: JSON.stringify([replyTo(rootOf(c, 99), hex(5000 + c * 100 + 99)), ...failingReplies]) };
        }
        return oldExec(command, args);
      };
      const many = createActivity({ owner, exec: manyExec, now: () => 1_000_000, home });
      for (let n = 0; n < 4; n++) await many.refresh();
      assert.deepEqual([many.current().status, many.current().channels.length], ["live", 22]);
      assert.ok(many.current().channels.every((entry, c) => entry.threads.find((t) => t.root === rootOf(c, 99)).workspace === `w${c}`));
      await many.close();
    }
    // A root read that returns an event of another channel names nothing.
    const foreign = createActivity({ owner, home, now: () => 1_000_000, exec: async (command, args) => {
      if (args.join(" ").startsWith("--format json messages thread")) {
        const event = args[args.indexOf("--event") + 1];
        return { code: 0, stdout: JSON.stringify([{ id: event, pubkey: gateway, kind: 9, created_at: 1, content: "Old", tags: [["h", "00000000-0000-4000-8000-000000000000"], ["paseo-workspace", "payments"]] }]) };
      }
      return busyExec(command, args);
    } });
    await foreign.refresh();
    const foreignThread = foreign.current().channels[0].threads.find((entry) => entry.root === failing.at(-1));
    assert.deepEqual([foreignThread.workspaceKnown, foreignThread.workspace], [false, null]);
    await foreign.close();
  }
  // Two workspace tags, or one on a channel member's root, name no workspace.
  const twice = summarize([{ ...gatewayRoot, tags: [["paseo-workspace", "payments"], ["paseo-workspace", "payments"]] }],
    (key) => key, new Set([owner, gateway]));
  assert.equal(twice.threads[0].workspace, null);
}
await rm(home);
await rm(realHome, { recursive: true });
// A delegated create's refusals get fixed wording; relay text never reaches the client.
for (const [stderr, expected] of [
  ["restricted: the gateway grant does not include the channel-create permission", /no longer lets this daemon create workspaces/],
  ["restricted: the gateway has no active delegation", /grant to this daemon is not active/],
  ["restricted: the requested workspace slug already exists", /already have a workspace with this name/],
  ["restricted: the requested channel already exists", /already used for a different workspace/],
  ["error: SECRET relay text", /^Buzz could not confirm the workspace\. Retry/],
]) {
  assert.match(createFailure(stderr), expected);
  assert.doesNotMatch(createFailure(stderr), /restricted|SECRET/);
}
assert.equal(validWorkspaceName("Business"), true);
assert.equal(validWorkspaceName("x".repeat(65)), false);
assert.equal(validWorkspaceName("---"), false);
assert.equal(validWorkspaceName("a\u0007b"), false);
console.log("test-channels: ok");
