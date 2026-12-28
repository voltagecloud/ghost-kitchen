import assert from "node:assert/strict";
import { mkdtemp, readFile, readdir, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { createThreads } from "./channels/server/threads.mjs";
import { FIRST_LIMIT, FIRST_SECS, RETRY_MS, MAX_LIVE as DEFAULT_MAX_LIVE, createThreadWatch } from "./channels/server/thread-watch.mjs";
import { THREAD_KEY } from "./channels/shared/handoffs.mjs";
import { PROVIDER } from "./channels/shared/threads.mjs";

const MAX_LIVE = 40;

const hex = (n) => n.toString(16).padStart(64, "0");
const owner = hex(1), alice = hex(3), bob = hex(4);
const owned = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const shared = "11111111-2222-4333-8444-555555555555";
const private_ = "99999999-2222-4333-8444-555555555555";
const NOW = 1_800_000_000;
const home = "/home/paseo";
// What an older `buzz` prints for the unknown flag: exit 1 and a JSON user_error on stderr.
const OLD_CLI_STDERR = `${JSON.stringify({
  error: "user_error",
  message: "error: unexpected argument '--with-shared' found\n\n  tip: a similar argument exists: '--with-archived'\n\nUsage: buzz paseo workspace list --owner <OWNER> --with-archived\n\nFor more information, try '--help'.\n",
  retryable: false,
})}\n`;
const ok = (value) => ({ code: 0, stdout: JSON.stringify(value), stderr: "" });

async function fixture({ listing, viewer = owner } = {}) {
  const dir = await mkdtemp(join(tmpdir(), "thread-watch-"));
  const f = {
    dir, stateFile: join(dir, "buzz-thread-watch.json"), clock: NOW * 1000,
    imports: [], calls: [], agents: [], nextId: 1, reads: [], logs: [],
    // Events by channel.
    events: { [owned]: [], [shared]: [], [private_]: [] },
    listing: listing ?? (() => [{ slug: "pay", directory: "pay", channel: owned }]),
  };
  let n = 100;
  f.root = (channel, at, pubkey = alice) => {
    const id = hex(n++);
    f.events[channel].push({ id, pubkey, kind: 9, content: `thread ${id.slice(-3)}`, created_at: at, tags: [["h", channel]] });
    return id;
  };
  f.exec = async (command, args) => {
    f.calls.push([command, ...args].join(" "));
    if (command === "paseo") {
      const cwd = args[args.indexOf("--cwd") + 1], sessionId = args[args.indexOf("--") + 1];
      await new Promise((resolve) => setTimeout(resolve, 2));
      f.onImport?.(sessionId);
      f.imports.push({ cwd, sessionId });
      const existing = f.agents.find((agent) => agent.persistence.sessionId === sessionId);
      if (existing) { existing.archivedAt = null; return ok({ agentId: existing.id }); }
      const id = `agent-${f.nextId++}`;
      f.agents.push({ id, cwd, archivedAt: null, metadata: {}, persistence: { provider: PROVIDER, sessionId } });
      return ok({ agentId: id });
    }
    const line = args.join(" ");
    if (line === `paseo workspace list --owner ${viewer} --with-shared`) {
      if (f.listError) return f.listError;
      // An older CLI rejects the flag; it prints a bare array.
      const listed = f.listing();
      return Array.isArray(listed) ? { code: 1, stdout: "", stderr: OLD_CLI_STDERR } : ok(listed);
    }
    if (line === `paseo workspace list --owner ${viewer}`) {
      const listed = f.listing();
      return ok(Array.isArray(listed) ? listed : listed.workspaces);
    }
    if (line === "--format compact users get") return ok([{ pubkey: hex(900) }]);
    if (line.startsWith("--format json messages get")) {
      const channel = args[args.indexOf("--channel") + 1];
      f.reads.push(channel);
      const since = Number(args[args.indexOf("--since") + 1]);
      const before = args.includes("--before") ? Number(args[args.indexOf("--before") + 1]) : Infinity;
      const limit = args.includes("--limit") ? Number(args[args.indexOf("--limit") + 1]) : Infinity;
      // The relay returns the newest messages first, up to the limit; `--before` is inclusive.
      return ok(f.events[channel].filter((event) => event.created_at >= since && event.created_at <= before)
        .sort((a, b) => b.created_at - a.created_at).slice(0, limit));
    }
    if (line.startsWith("--format json messages thread")) {
      const id = args[args.indexOf("--event") + 1];
      const found = Object.values(f.events).flat().find((event) => event.id === id);
      return ok(found ? [found] : []);
    }
    throw new Error(`unexpected ${line}`);
  };
  f.paseo = {
    agents: {
      async list({ filter, page }) {
        const all = f.agents.filter((agent) => filter.includeArchived || !agent.archivedAt);
        const start = page.cursor ? Number(page.cursor) : 0;
        const more = start + page.limit < all.length;
        return {
          entries: all.slice(start, start + page.limit).map((agent) => ({ agent: structuredClone(agent) })),
          pageInfo: { hasMore: more, nextCursor: more ? String(start + page.limit) : null },
        };
      },
      ref: (id) => ({ async setMetadata(patch) { f.onMetadata?.(f.agents.find((agent) => agent.id === id)); Object.assign(f.agents.find((agent) => agent.id === id).metadata, patch); } }),
    },
  };
  f.threads = createThreads({ owner: viewer, exec: f.exec, home });
  f.watch = (options = {}) => {
    const watch = createThreadWatch({
      owner: viewer, providers: async () => ({ worker: { extends: "acp", command: ["buzz", "acp-bridge"] } }), threads: f.threads, stateFile: f.stateFile, exec: f.exec, now: () => f.clock, intervalMs: 3_600_000, maxLive: MAX_LIVE,
      log: (line) => f.logs.push(line), ...options,
    });
    // Attach through the same path the plugin uses, without starting a timed tick.
    watch.attach(f.paseo);
    return watch;
  };
  f.live = (count, provider = "worker") => {
    for (let i = 0; i < count; i++) f.agents.push({ id: `other-${i}`, cwd: "/x", archivedAt: null, metadata: {}, persistence: { provider, sessionId: `s${i}` } });
  };
  return f;
}

const settle = async (watch) => { await watch.tick(); await watch.tick(); };

test("first read imports the latest 25 threads of 7 days, from every author", async () => {
  const f = await fixture();
  const old = f.root(owned, NOW - FIRST_SECS - 3600);
  const roots = [];
  for (let i = 0; i < 60; i++) roots.push(f.root(owned, NOW - 100 - i, i % 2 ? bob : alice));
  const watch = f.watch();
  await settle(watch);
  await watch.close();
  // Newest first, up to the bound (and never past the daemon's live limit).
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), roots.slice(0, Math.min(MAX_LIVE, FIRST_LIMIT)));
  // The owner archives them; nothing past the bound follows.
  for (const agent of f.agents) agent.archivedAt = "x";
  f.clock += 120_000;
  await settle(f.watch());
  const imported = f.imports.map((entry) => entry.sessionId);
  assert.deepEqual(imported, roots.slice(0, FIRST_LIMIT), "the 25 most recent threads, once each");
  assert.ok(!imported.includes(old), "a thread older than 7 days stays out");
  assert.ok(f.imports.every((entry) => entry.cwd === `${home}/workspaces/pay`));
  assert.ok(f.calls.every((call) => !/messages (send|post)/.test(call)), "no prompt or message is sent");
  await settle(f.watch());
  assert.equal(f.imports.length, FIRST_LIMIT, "threads past the bound are not imported later");
});

test("progress survives a restart; a new root imports once, written atomically", async () => {
  const f = await fixture();
  f.root(owned, NOW - 50);
  const first = f.watch();
  await settle(first); await first.close();
  assert.equal(f.imports.length, 1);
  const saved = JSON.parse(await readFile(f.stateFile, "utf8"));
  assert.ok(saved.channels[owned].cursor >= NOW);
  assert.deepEqual((await readdir(f.dir)).filter((name) => name.endsWith(".tmp")), []);
  f.clock += 120_000;
  const fresh = f.root(owned, NOW + 60);
  const second = f.watch();
  await settle(second); await second.close();
  assert.deepEqual(f.imports.map((entry) => entry.sessionId).slice(1), [fresh]);
  // A daemon whose state file is lost does not duplicate: the session is found.
  await writeFile(f.stateFile, "not json");
  const third = f.watch();
  await settle(third); await third.close();
  assert.equal(f.agents.length, 2);
});

test("a manual open racing the watcher shares one import", async () => {
  const f = await fixture();
  const id = f.root(owned, NOW - 10);
  const watch = f.watch();
  const [opened] = await Promise.all([f.threads.open({ channel: owned, root: id, directory: "pay" }, f.paseo), watch.tick()]);
  await settle(watch); await watch.close();
  assert.ok(opened.agentId);
  assert.equal(f.imports.filter((entry) => entry.sessionId === id).length, 1);
  assert.equal(f.agents.length, 1);
});

test("an archived session is not revived by the watcher", async () => {
  const f = await fixture();
  const id = f.root(owned, NOW - 10);
  f.agents.push({ id: "gone", cwd: `${home}/workspaces/pay`, archivedAt: "2026-01-01", metadata: {}, persistence: { provider: PROVIDER, sessionId: id } });
  const watch = f.watch();
  await settle(watch); await watch.close();
  assert.equal(f.imports.length, 0);
  assert.ok(f.agents[0].archivedAt);
  // A thread the owner removes later is not re-imported on later reads either.
  const later = f.watch();
  f.clock += 120_000;
  await settle(later); await later.close();
  assert.equal(f.imports.length, 0);
  // The owner's own open still revives it.
  await f.threads.open({ channel: owned, root: id, directory: "pay" }, f.paseo);
  assert.equal(f.agents[0].archivedAt, null);
});

test("native chats leave room for a thread and restart does not duplicate it", async () => {
  const f = await fixture();
  f.live(105, "claude");
  f.live(3, PROVIDER);
  const root = f.root(owned, NOW - 1);
  f.root(private_, NOW - 2);
  for (let i = 0; i < 2; i++) {
    const watch = f.watch();
    await settle(watch);
    await watch.close();
  }
  assert.deepEqual(f.imports, [{ cwd: `${home}/workspaces/pay`, sessionId: root }]);
  assert.ok(!f.reads.includes(private_));
});

test("an incomplete agent scan retains work and warns once until recovery", async () => {
  const f = await fixture();
  f.live(2001, "claude");
  const root = f.root(owned, NOW - 1);
  const list = f.paseo.agents.list;
  f.paseo.agents.list = query => query.page.cursor ? { entries: [], pageInfo: { hasMore: true } } : list(query);
  const watch = f.watch();
  await settle(watch);
  assert.equal(f.imports.length, 0);
  assert.equal(f.logs.filter((line) => line.includes("cannot count sessions")).length, 1);
  assert.ok(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work[root]);
  f.agents[0].archivedAt = "x";
  for (let i = 0; i < 6; i++) {
    f.clock += 3600_000;
    await watch.tick();
  }
  assert.deepEqual(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work[root], { at: NOW - 1 });
  f.paseo.agents.list = list;
  await settle(watch);
  await watch.close();
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), [root]);
});

test("expired work is pruned while a newer root waits at capacity", async () => {
  const f = await fixture();
  f.live(2001, "claude");
  f.live(MAX_LIVE);
  f.root(owned, NOW - 1);
  const watch = f.watch();
  await settle(watch);
  f.clock += (FIRST_SECS + 60) * 1000;
  const fresh = f.root(owned, f.clock / 1000 - 1);
  await settle(watch);
  await watch.close();
  assert.deepEqual(Object.keys(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work), [fresh]);
});

test("default MAX_LIVE is high when BUZZ_MAX_BRIDGES is unset", () => {
  if (!process.env.BUZZ_MAX_BRIDGES) {
    assert.ok(DEFAULT_MAX_LIVE >= 10000, `expected high default MAX_LIVE, got ${DEFAULT_MAX_LIVE}`);
  }
});

test("imports stop at 40 live Buzz bridges and resume below that", async () => {
  const f = await fixture();
  f.live(MAX_LIVE - 2);
  const ids = [f.root(owned, NOW - 1), f.root(owned, NOW - 2), f.root(owned, NOW - 3)];
  const watch = f.watch();
  await settle(watch);
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), [ids[0], ids[1]], "only the room that is left, newest first");
  await settle(watch);
  assert.equal(f.imports.length, 2, "a full daemon imports nothing");
  const warnings = () => f.logs.filter((line) => line.includes("bridge budget"));
  assert.equal(warnings().length, 1);
  f.clock += 15 * 60_000;
  await settle(watch);
  assert.equal(warnings().length, 2);
  f.agents.find((agent) => agent.id === "other-0").archivedAt = "x";
  f.clock += 120_000;
  await settle(watch); await watch.close();
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), ids, "the held-back thread imports once there is room");
  // The held-back root survives a restart.
  const saved = JSON.parse(await readFile(f.stateFile, "utf8"));
  assert.deepEqual(saved.channels[owned].work, {});
});

test("shared channels are watched; a channel outside the list is never read", async () => {
  const f = await fixture({
    listing: () => ({
      workspaces: [{ slug: "pay", directory: "pay", channel: owned }],
      shared: [{ channel: shared, name: "Team", directory: `@${shared}`, can_post: false }],
    }),
  });
  const mine = f.root(owned, NOW - 10), theirs = f.root(shared, NOW - 20, bob);
  f.root(private_, NOW - 5);
  const watch = f.watch();
  await settle(watch); await watch.close();
  assert.deepEqual(new Set(f.imports.map((entry) => entry.sessionId)), new Set([mine, theirs]));
  assert.ok(f.imports.find((entry) => entry.sessionId === theirs).cwd.endsWith(`/workspaces/@${shared}`));
  assert.ok(!f.reads.includes(private_));
});

test("an older CLI without `shared` still lists the owned channels", async () => {
  const f = await fixture();
  f.root(owned, NOW - 10);
  const watch = f.watch();
  await settle(watch); await watch.close();
  assert.equal(f.imports.length, 1);
});

test("a shared entry whose directory is not @<channel> fails the list", async () => {
  const f = await fixture({
    listing: () => ({ workspaces: [], shared: [{ channel: shared, name: "x", directory: "pay", can_post: true }] }),
  });
  f.root(shared, NOW - 10);
  const watch = f.watch();
  await settle(watch); await watch.close();
  assert.equal(f.imports.length, 0);
  assert.ok(!f.reads.includes(shared));
});

test("an unreadable state file stops imports instead of starting over", async () => {
  const f = await fixture();
  f.root(owned, NOW - 10);
  await writeFile(f.stateFile, "{not json");
  const watch = f.watch();
  await settle(watch); await watch.close();
  assert.equal(f.imports.length, 0, "a deleted session is not revived by a fresh first read");
  assert.ok(f.logs.some((line) => /state unreadable/.test(line)), f.logs.join("\n"));
});

test("a failed save stops imports until a later save works in the same watcher", async () => {
  const f = await fixture();
  f.root(owned, NOW - 10); f.root(owned, NOW - 20);
  // A directory where the temp file must go makes every save fail.
  const { mkdir, rm } = await import("node:fs/promises");
  await mkdir(`${f.stateFile}.tmp`);
  const watch = f.watch();
  await settle(watch);
  assert.equal(f.imports.length, 0, "no import runs while its selection cannot be saved");
  // Once the cause is cleared, the same watcher saves and imports again.
  await rm(`${f.stateFile}.tmp`, { recursive: true });
  f.clock += 120_000;
  await settle(watch); await watch.close();
  assert.equal(f.imports.length, 2, "imports resume after a successful save");
  assert.ok(JSON.parse(await readFile(f.stateFile, "utf8")).channels, "progress is on disk");
});

test("leaving a shared channel stops its reads; rejoining imports only new roots, once", async () => {
  let member = true;
  const f = await fixture({
    listing: () => ({
      workspaces: [{ slug: "pay", directory: "pay", channel: owned }],
      shared: member ? [{ channel: shared, name: "Team", directory: `@${shared}`, can_post: true }] : [],
    }),
  });
  const before = f.root(shared, NOW - 20, bob);
  const watch = f.watch();
  await settle(watch);
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), [before]);
  // Leave: the CLI stops listing the channel, so the watcher stops reading it.
  member = false;
  f.clock += 120_000;
  const reads = f.reads.filter((channel) => channel === shared).length;
  const away = f.root(shared, NOW + 60, bob);
  await settle(watch); await watch.close();
  assert.equal(f.reads.filter((channel) => channel === shared).length, reads, "a channel no longer listed is not read");
  assert.equal(f.imports.length, 1);
  // Rejoin after a restart: the root imported before is not opened again.
  member = true;
  f.clock += 120_000;
  const after = f.root(shared, NOW + 200, alice);
  const again = f.watch();
  await settle(again); await again.close();
  const ids = f.imports.map((entry) => entry.sessionId);
  assert.equal(ids.filter((id) => id === before).length, 1, "no duplicate of the earlier import");
  assert.deepEqual(new Set(ids.slice(1)), new Set([away, after]));
  assert.ok(f.imports.slice(1).every((entry) => entry.cwd.endsWith(`/workspaces/@${shared}`)));
  assert.equal(f.agents.length, 3);
});

test("a restart before the session exists retries the import; after it, a removal stays removed", async () => {
  const f = await fixture();
  const roots = [];
  for (let i = 0; i < 6; i++) roots.push(f.root(owned, NOW - 100 - i, i % 2 ? bob : alice));
  // The state on disk at a crash: before the second import creates its session ...
  let before = null, after = null;
  f.onImport = (sessionId) => { if (sessionId === roots[1]) before = readFile(f.stateFile, "utf8"); };
  // ... and right after it did, before the import finished its other steps.
  f.onMetadata = (agent) => { if (agent.persistence.sessionId === roots[1] && !after) after = readFile(f.stateFile, "utf8"); };
  const watch = f.watch();
  await settle(watch); await watch.close();
  assert.equal(f.imports.length, 6);
  const restart = async (text, keep) => {
    await writeFile(f.stateFile, await text);
    f.agents = f.agents.filter((agent) => keep.includes(agent.persistence.sessionId));
    f.imports = []; f.onImport = null; f.onMetadata = null;
    f.clock += 120_000;
    const again = f.watch();
    await settle(again); await again.close();
    return new Set(f.imports.map((entry) => entry.sessionId));
  };
  // No session was created for the second root, so it imports again, with the rest.
  assert.deepEqual(await restart(before, [roots[0]]), new Set(roots.slice(1)));
  // Its session was created and the owner then removed it: it is not revived.
  assert.deepEqual(await restart(after, [roots[0]]), new Set(roots.slice(2)));
});

test("a root opened by hand and removed before the next poll is not opened again", async () => {
  const f = await fixture();
  f.root(owned, NOW - 50);
  const watch = f.watch();
  await settle(watch);
  f.clock += 120_000;
  const fresh = f.root(owned, NOW + 60);
  await f.threads.open({ channel: owned, root: fresh, directory: "pay" }, f.paseo);
  assert.equal(f.imports.length, 2);
  f.agents = []; // the owner removes the sessions before the next poll
  await settle(watch); await watch.close();
  assert.equal(f.imports.length, 2, "the watcher does not open it again");
  f.clock += 120_000;
  const again = f.watch();
  await settle(again); await again.close();
  assert.equal(f.imports.length, 2, "nor after a restart");
});

test("failed imports wait for their retry deadline, also at capacity", async () => {
  const f = await fixture();
  const id = f.root(owned, NOW - 10);
  let fail = true, tries = 0;
  const real = f.exec;
  f.threads = createThreads({
    owner, home,
    exec: async (command, args) => {
      if (command === "paseo") tries++;
      return fail && command === "paseo" ? { code: 1, stdout: "", stderr: "boom" } : real(command, args);
    },
  });
  const watch = f.watch();
  await settle(watch);
  const attempts = () => tries;
  assert.equal(attempts(), 1, "two ticks at the same clock make one attempt");
  f.clock += 59_000;
  await settle(watch);
  assert.equal(attempts(), 1, "not before the deadline");
  f.live(MAX_LIVE);
  f.clock += 2_000;
  await settle(watch);
  assert.equal(attempts(), 1, "a full daemon makes no attempt");
  const saved = JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned];
  assert.equal(saved.work[id].retry.attempts, 1, "the failure stays one entry with its deadline");
  f.agents = [];
  fail = false;
  await settle(watch); await watch.close();
  assert.equal(f.imports.filter((entry) => entry.sessionId === id).length, 1);
});

test("a failed shared list is not read as leaving the shared channels", async () => {
  const f = await fixture({
    listing: () => ({
      workspaces: [{ slug: "pay", directory: "pay", channel: owned }],
      shared: [{ channel: shared, name: "Team", directory: `@${shared}`, can_post: true }],
    }),
  });
  f.root(shared, NOW - 20, bob);
  const watch = f.watch();
  await settle(watch);
  f.listError = { code: 2, stdout: "", stderr: "relay read timed out" };
  f.clock += 120_000;
  await settle(watch); await watch.close();
  assert.ok(!f.calls.includes(`buzz paseo workspace list --owner ${owner}`), "no owned-only fallback");
  const saved = JSON.parse(await readFile(f.stateFile, "utf8"));
  assert.equal(saved.channels[shared].retiredAt, undefined, "the shared channel is not retired");
  await assert.rejects(f.threads.open({ channel: shared, root: hex(999), directory: `@${shared}` }, f.paseo), /workspace list failed/);
});

test("only the real usage error falls back to the owned list; other failures propagate", async () => {
  const f = await fixture();
  const real = f.exec;
  const failWith = (result) => {
    const exec = async (command, args) => (args.join(" ") === `paseo workspace list --owner ${owner} --with-shared` ? result : real(command, args));
    return createThreads({ owner, exec, home }).bound();
  };
  const envelope = (message) => `${JSON.stringify({ error: "user_error", message, retryable: false })}\n`;
  await assert.rejects(failWith({ code: 1, stdout: "", stderr: envelope("error: unexpected argument '--other' found") }), /workspace list failed/);
  await assert.rejects(failWith({ code: 2, stdout: "", stderr: OLD_CLI_STDERR }), /workspace list failed/);
  await assert.rejects(failWith({ code: 1, stdout: "", stderr: "unexpected argument '--with-shared' found" }), /workspace list failed/);
  assert.equal((await failWith({ code: 1, stdout: "", stderr: OLD_CLI_STDERR })).length, 1);
});

test("26 new roots in one poll import 25, then the 26th on the next pass", async () => {
  const f = await fixture();
  f.root(owned, NOW - 50);
  const watch = f.watch();
  await settle(watch);
  f.imports = [];
  f.clock += 120_000;
  const roots = [];
  for (let i = 0; i < 26; i++) roots.push(f.root(owned, NOW + 100 - i));
  await watch.tick();
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), roots.slice(0, 25));
  const saved = JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned];
  assert.deepEqual(Object.keys(saved.work), [roots[25]], "the 26th stays waiting, durably");
  await watch.tick(); await watch.close();
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), roots, "imported next pass");
});

test("a truncated steady-state read keeps a continuation for the unread roots", async () => {
  const f = await fixture();
  f.root(owned, NOW - 50);
  const watch = f.watch();
  await settle(watch);
  f.live(MAX_LIVE); // no room: roots are only recorded
  f.clock += 120_000;
  const roots = [];
  for (let i = 0; i < 450; i++) roots.push(f.root(owned, NOW + 1000 - i));
  await watch.tick();
  let saved = JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned];
  assert.ok(saved.pending, "the unread range is kept");
  await watch.tick(); await watch.tick();
  saved = JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned];
  assert.ok(saved.pending.until < saved.pending.from, "the continuation completes");
  assert.deepEqual(new Set(roots.filter((root) => root in saved.work)), new Set(roots), "every root is recorded for import");
  f.agents = []; f.imports = []; // room again: they import over later passes, 25 at a time
  for (let i = 0; i < 20; i++) await watch.tick();
  await watch.close();
  assert.equal(new Set(f.imports.map((entry) => entry.sessionId)).size, 40, "all of them, bounded by the live-agent budget");
});

for (const [limit, count, provider] of [
  ["bridge budget", MAX_LIVE - 1, "worker"],
  ["bridge budget at 2000", 1999, "claude"],
]) {
  test(`a created session consumes the last slot despite metadata failure (${limit})`, async () => {
    const f = await fixture();
    f.live(count, provider);
    const maxLive = provider === "claude" ? 1 : MAX_LIVE;
    const first = f.root(owned, NOW - 1), waiting = f.root(owned, NOW - 2);
    f.onMetadata = () => { throw new Error("metadata unavailable"); };
    const watch = f.watch({ maxLive });
    await settle(watch);
    await watch.close();
    assert.equal(f.imports.length, 1);
    assert.equal(f.imports[0].sessionId, first);
    const state = JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned];
    assert.deepEqual(state.work, { [waiting]: { at: NOW - 2 } });
    assert.ok(f.logs.some((line) => line.includes("bridge budget")));
    f.onMetadata = null;
    f.agents.at(-1).archivedAt = "closed";
    f.clock += 120_000;
    const restarted = f.watch({ maxLive });
    await settle(restarted);
    await restarted.close();
    assert.deepEqual(f.imports.map(({ sessionId }) => sessionId), [first, waiting]);
  });
}

test("after capacity returns an existing chat leaves the free slot for a queued root", async () => {
  const f = await fixture();
  f.live(MAX_LIVE - 1);
  const existing = f.root(owned, NOW - 1), waiting = f.root(owned, NOW - 2);
  f.agents.push({ id: "existing", metadata: {}, persistence: { provider: PROVIDER, sessionId: existing } });
  const watch = f.watch();
  await settle(watch);
  assert.equal(f.imports.length, 0);
  assert.equal(f.logs.filter((line) => line.includes("bridge budget (40/40)")).length, 1);
  assert.ok(!f.logs.some((line) => line.includes("scan limit")));
  f.agents[0].archivedAt = "x";
  f.clock += 60_000;
  await settle(watch);
  await watch.close();
  assert.deepEqual(f.imports, [{ cwd: `${home}/workspaces/pay`, sessionId: waiting }]);
});

for (const mode of ["normal", "stalled alias", "moved"]) test(`a timed-out import consumes the last bridge slot (${mode})`, async () => {
  const f = await fixture();
  f.live(MAX_LIVE - 1);
  const first = f.root(owned, NOW - 1, owner), waiting = f.root(owned, NOW - 2);
  f.events[owned][0].tags.push(["d", `buzz-acp:${shared}`]);
  const alias = { id: "alias", provider: PROVIDER, metadata: {}, persistence: { provider: PROVIDER, sessionId: shared } };
  const ref = f.paseo.agents.ref;
  let reads = 0;
  f.paseo.agents.ref = id => id !== alias.id ? {
    ...ref(id),
    timeline: { refetch: async () => {
      const agent = { ...f.agents.find(a => a.id === id), provider: PROVIDER, lastUserMessageAt: null };
      if (mode === "moved") agent.metadata = { [THREAD_KEY]: `buzz://message?channel=${owned}&id=${hex(50)}` };
      return { agent, entries: [], epoch: "live" };
    } },
  } : { timeline: { refetch() {
    reads++;
    return new Promise(() => {});
  } } };
  f.threads = createThreads({
    owner, home,
    exec: async (command, args) => {
      const result = await f.exec(command, args);
      if (mode === "stalled alias" && command === "paseo") f.agents[0] = alias;
      return command === "paseo" ? { code: -1, stdout: "", stderr: "timeout" } : result;
    },
  });
  const watch = f.watch();
  await settle(watch);
  await watch.close();
  assert.equal(reads, 0);
  assert.deepEqual(f.imports.map(({ sessionId }) => sessionId), [first]);
  const state = JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned];
  assert.ok(state.work[waiting]);
  assert.equal(first in state.work, mode === "moved");
  assert.equal(first in state.handled, mode !== "moved");
  if (mode !== "moved") assert.equal(f.agents.at(-1).metadata[THREAD_KEY], `buzz://message?channel=${owned}&id=${first}`);
});

function managed(f, capacity) {
  return f.watch({
    admission: true,
    exec: (command, args) => command === "buzz" && args[0] === "bridge-capacity"
      ? ok({ limit: 40, contention: owned, ...capacity }) : f.exec(command, args),
  });
}

test("50 Buzz records, 42 closed: process admission imports once in the bound workspace", async () => {
  const f = await fixture();
  f.live(47);
  f.live(3, PROVIDER);
  f.live(6, "claude");
  f.agents.forEach((agent, i) => {
    agent.status = i < 42 ? "closed" : i < 46 ? "idle" : i < 48 ? "error" : "running";
  });
  const history = structuredClone(f.agents);
  const root = f.root(owned, NOW - 1);
  f.root(private_, NOW - 1);
  for (const free of [32, 31]) {
    const watch = managed(f, { free });
    await settle(watch);
    await watch.close();
  }
  assert.deepEqual(f.agents.slice(0, 56), history);
  assert.deepEqual(f.imports, [{ cwd: `${home}/workspaces/pay`, sessionId: root }]);
  assert.ok(!f.reads.includes(private_));
  assert.ok(!f.calls.some((call) => /messages send|paseo run/.test(call)));
});

test("a reopen wins slot 40 and exits before recheck: the root survives contention and restart", async () => {
  const f = await fixture();
  const capacity = { free: 1 };
  const root = f.root(owned, NOW - 1);
  let races = 0;
  f.threads = createThreads({
    owner, home,
    exec: async (command, args) => {
      if (command === "paseo" && races < 6) {
        capacity.contention = ++races % 2 ? shared : private_;
        return { code: 1, stdout: "", stderr: "all 40 Buzz bridges are in use; retry when a bridge exits" };
      }
      return f.exec(command, args);
    },
  });
  const watch = managed(f, capacity);
  for (let i = 0; i < 6; i++) {
    await watch.tick();
    f.clock += 60_000;
  }
  await watch.close();
  assert.equal(races, 6);
  assert.deepEqual(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work[root], { at: NOW - 1 });
  capacity.free = 0;
  const next = managed(f, capacity);
  await settle(next);
  assert.equal(f.imports.length, 0);
  capacity.free = 1;
  await settle(next);
  await next.close();
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), [root]);
});

test("another launch's contention never releases a lost import response's reservation, even across restart", async () => {
  const f = await fixture();
  const capacity = { free: 2 };
  const root = f.root(owned, NOW - 1);
  let launches = 0, commit;
  f.threads = createThreads({ owner, home, exec: async (command, args) => {
    if (command !== "paseo") return f.exec(command, args);
    launches++;
    commit = () => f.exec(command, args);
    // A different bridge loses its lease race while this response is lost.
    capacity.contention = shared;
    return { code: 1, stdout: "", stderr: "lost connection to the daemon" };
  } });
  for (let restart = 0; restart < 2; restart++) {
    const watch = managed(f, capacity);
    for (let i = 0; i < 3; i++) {
      await watch.tick();
      f.clock += 60 * 60_000;
    }
    await watch.close();
  }
  // Retried on the schedule, always the same session, in the one slot it holds.
  assert.ok(launches > 1 && launches <= RETRY_MS.length + 2, `${launches} launches`);
  const { withImportLock } = await import("./channels/server/bridge-capacity.mjs");
  await withImportLock(f.dir, claims => assert.ok(claims.pending(`${PROVIDER}\0${root}`)));
  const before = launches;
  await commit();
  const watch = managed(f, capacity);
  await settle(watch);
  await watch.close();
  assert.equal(launches, before);
  assert.deepEqual(f.imports.map(entry => entry.sessionId), [root]);
});

test("a census of slow records finishes over several deadlines and rereads only changes", async () => {
  const { agentRecords } = await import("./restore.mjs");
  const { readdir, mkdir, writeFile, rm, stat } = await import("node:fs/promises");
  const f = await fixture();
  const dir = `${f.dir}/census`;
  await mkdir(dir);
  const record = sessionId => JSON.stringify({ provider: "native", persistence: { provider: "native", sessionId } });
  for (let i = 0; i < 10_001; i += 500) {
    await Promise.all(Array.from({ length: Math.min(500, 10_001 - i) }, (_, n) => writeFile(`${dir}/${i + n}.json`, record(`s${i + n}`))));
  }
  await new Promise(resolve => setTimeout(resolve, 100));
  let reads = 0;
  const slow = ms => new Promise(resolve => setTimeout(resolve, ms));
  const reader = {
    stat: async file => { await slow(2); return stat(file, { bigint: true }); },
    source: async file => { reads++; await slow(5); return readFile(file, "utf8"); },
  };
  const scan = signal => agentRecords(dir, readdir, signal, undefined, undefined, reader);
  let records, slices = 0;
  while (!records) {
    assert.ok(++slices < 10, "the census must make progress");
    try { records = await scan(AbortSignal.timeout(3000)); }
    catch (error) { assert.equal(error.name, "TimeoutError"); }
    // Let a cut-off slice settle its outstanding reads.
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  assert.ok(slices > 1);
  assert.equal(records.total, 10_001);
  assert.equal(records.sessions.size, 10_001);
  assert.ok(reads <= 10_001 + 16 * slices, `${reads} reads`);
  reads = 0;
  await writeFile(`${dir}/500.json`, record("replaced"));
  await rm(`${dir}/501.json`);
  const next = await scan();
  assert.equal(reads, 1);
  assert.equal(next.total, 10_000);
  assert.ok(next.sessions.has("native\0replaced"));
  assert.ok(!next.sessions.has("native\0s500"));
  assert.ok(!next.sessions.has("native\0s501"));
});

test("managed admission fails closed on an invalid snapshot and then crosses 2000 records", async () => {
  const f = await fixture();
  const capacity = { free: 41 };
  f.root(owned, NOW - 1);
  f.root(owned, NOW - 2);
  const watch = managed(f, capacity);
  await settle(watch);
  assert.equal(f.imports.length, 0);
  f.live(1999, "claude");
  capacity.free = 40;
  await settle(watch);
  await watch.close();
  assert.equal(f.imports.length, 2);
  assert.equal(f.agents.length, 2001);
});

test("restore and watcher serialize at 1999 and preserve queued work", async () => {
  const { restore } = await import("./restore.mjs");
  const { mkdir, link } = await import("node:fs/promises");
  const f = await fixture();
  const dir = join(f.dir, "agents");
  await mkdir(dir);
  const record = join(dir, "0.json");
  await writeFile(record, JSON.stringify({ provider: "claude" }));
  for (let i = 1; i < 1999; i++) await link(record, join(dir, `${i}.json`));
  f.live(1999, "claude");
  const root = f.root(owned, NOW - 1);
  const capacity = { free: 0 };
  const watch = managed(f, capacity);
  await watch.tick();
  capacity.free = 2;
  let attempts = 0;
  const results = await restore({
    admission: true, home: f.dir, paseoHome: f.dir,
    providers: [{ id: "worker", sessions: [{ sessionId: "restored", updated: NOW }] }],
    exec: async (command) => {
      if (command === "buzz") return ok({ free: 2, limit: 40, contention: owned });
      attempts++;
      // Restore owns the record reservation but has not committed it yet.
      await watch.tick();
      f.live(1);
      return ok({});
    },
  });
  assert.equal(results[0].state, "imported");
  assert.equal(attempts, 1);
  assert.equal(f.agents.length, 2000);
  assert.equal(f.imports.length, 0);
  assert.ok(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work[root]);
  await settle(watch);
  await watch.close();
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), [root]);
});

test("a timed-out import still reserves the last bridge slot across watcher restart until the daemon commits", async () => {
  const f = await fixture();
  f.live(1999, "claude");
  const late = f.root(owned, NOW - 1);
  const waiting = f.root(owned, NOW - 2);
  let commit;
  const attempts = [];
  f.threads = createThreads({ owner, home, exec: async (command, args) => {
    if (command !== "paseo" || commit) return f.exec(command, args);
    attempts.push(args.at(-1));
    commit = () => f.exec(command, args);
    return { code: -1, stdout: "", stderr: "timeout" };
  } });
  const watch = managed(f, { free: 1 });
  await watch.tick();
  await watch.close();
  const restarted = managed(f, { free: 1 });
  await settle(restarted);
  assert.deepEqual(attempts, [late]);
  assert.equal(f.imports.length, 0);
  await commit();
  await settle(restarted);
  assert.equal(f.agents.length, 2001);
  await settle(restarted);
  await restarted.close();
  assert.deepEqual(f.imports.map(i => i.sessionId), [late, waiting]);
});

async function restoreSessions(f, ids, dispatch) {
  const { restore } = await import("./restore.mjs");
  return restore({
    admission: true, home: f.dir, paseoHome: f.dir,
    providers: [{ id: "worker", sessions: ids.map(sessionId => ({ sessionId, updated: NOW })) }],
    exec: async (command, args) => command === "buzz"
      ? ok({ free: 40, limit: 40, contention: owned }) : dispatch(args.at(-1)),
  });
}

test("stalled workspace discovery leaves restore free to import on its first attempt", async () => {
  const f = await fixture();
  const entered = Promise.withResolvers(), resume = Promise.withResolvers();
  const bound = f.threads.bound;
  f.threads.bound = async () => { entered.resolve(); await resume.promise; return bound(); };
  const watch = managed(f, { free: 40 });
  await entered.promise;
  try {
    const results = await restoreSessions(f, ["one"], () => ok({}));
    assert.equal(results[0].state, "imported");
  } finally {
    resume.resolve();
    await watch.close();
  }
});

test("a rejected restore lane retains the lock until the sibling finishes", async () => {
  const f = await fixture();
  const entered = Promise.withResolvers(), resume = Promise.withResolvers();
  const done = restoreSessions(f, ["fail", "slow"], async id => {
    if (id === "fail") throw new Error("lane failed");
    entered.resolve();
    await resume.promise;
    return ok({});
  });
  await entered.promise;
  await new Promise(resolve => setImmediate(resolve));
  try {
    await assert.rejects(restoreSessions(f, ["other"], () => ok({})), { errcode: 5 });
  } finally {
    resume.resolve();
    assert.deepEqual((await done).map(r => r.state), ["import_failed", "imported"]);
  }
  assert.equal((await restoreSessions(f, ["other"], () => ok({})))[0].state, "imported");
});

test("restore timeout reserves the last bridge slot against watcher dispatch until visible", async () => {
  const f = await fixture();
  f.live(1999, "claude");
  const root = f.root(owned, NOW - 1);
  const results = await restoreSessions(f, ["s0"], () => ({ code: -1 }));
  assert.equal(results[0].state, "import_failed");
  const watch = managed(f, { free: 1 });
  await settle(watch);
  assert.equal(f.imports.length, 0);
  f.live(1, "worker");
  await settle(watch);
  assert.equal(f.agents.length, 2001);
  await settle(watch);
  await watch.close();
  assert.deepEqual(f.imports.map(i => i.sessionId), [root]);
});

async function history(f, count) {
  const { mkdir, link } = await import("node:fs/promises");
  const dir = join(f.dir, "agents");
  await mkdir(dir);
  const record = join(dir, "0.json");
  await writeFile(record, JSON.stringify({ provider: "claude" }));
  for (let i = 1; i < count; i++) await link(record, join(dir, `${i}.json`));
  return dir;
}

const freeSlot = () => ok({ free: 1, limit: 40, contention: owned });

test("restore tolerates native creation before or during its probe, and imports once without it", async () => {
  const { restore } = await import("./restore.mjs");
  const { rm } = await import("node:fs/promises");
  const f = await fixture();
  const dir = await history(f, 1999);
  for (const timing of ["during", "before", "never"]) {
    const file = join(dir, "last.json");
    const native = () => writeFile(file, JSON.stringify({ provider: "claude" }));
    if (timing === "before") await native();
    let attempts = 0;
    const [result] = await restore({
      admission: true, home: f.dir, paseoHome: f.dir,
      providers: [{ id: "worker", sessions: [{ sessionId: "retry" }] }],
      exec: async command => {
        if (command === "buzz") {
          if (timing === "during") await native();
          return freeSlot();
        }
        attempts++;
        await writeFile(join(dir, "worker.json"), JSON.stringify({ provider: "worker" }));
        return ok({});
      },
    });
    assert.equal(attempts, 1, timing);
    assert.equal(result.state, "imported");
    assert.equal((await readdir(dir)).length, timing === "never" ? 2000 : 2001);
    if (timing !== "never") await rm(file);
  }
});

test("a moved hex alias does not block older managed imports, and is rechecked under the lock", async () => {
  for (const changed of [false, true, "full"]) {
    const f = await fixture();
    if (changed === "full") f.live(1998, "claude");
    const original = hex(84), moved = hex(85);
    const root = f.root(owned, NOW - 1, owner);
    f.events[owned][0].tags.push(["d", `buzz-acp:${original}`]);
    const older = f.root(owned, NOW - 2);
    const agent = { id: "switched", provider: PROVIDER, metadata: {}, persistence: { provider: PROVIDER, sessionId: original } };
    f.agents.push(agent);
    let probes = 0;
    const ref = f.paseo.agents.ref;
    f.paseo.agents.ref = (id) => id !== agent.id ? ref(id) : { timeline: { refetch: async () => {
      if (probes === 2 && changed === "full") f.agents.push({ id: "native", provider: "claude" });
      const live = probes >= 2 && changed === true ? root : moved;
      return { agent, entries: [{ item: { type: "tool_call", status: "completed", metadata: { title: "Buzz thread" },
        callId: `buzz-thread:${live}`, detail: { type: "unknown", output: { url: `buzz://message?channel=${owned}&id=${live}` } } } }] };
    } } };
    const watch = f.watch({ admission: true, exec: async (command, args) => {
      if (args[0] !== "bridge-capacity") return f.exec(command, args);
      probes++;
      return ok({ limit: 40, free: 3, contention: owned });
    } });
    await settle(watch);
    await watch.close();
    assert.deepEqual(f.imports.map(item => item.sessionId), changed === true ? [older] : [root, older]);
  }
});

test("watcher recounts after the final probe, including native and same-thread creation", async () => {
  for (const same of [false, true, "alias"]) {
    const f = await fixture();
    if (!same) f.live(1999, "claude");
    const root = f.root(owned, NOW - 1, owner);
    if (same === "alias") f.events[owned][0].tags.push(["d", `buzz-acp:${shared}`]);
    let probes = 0;
    const watch = f.watch({ admission: true, exec: async (command, args) => {
      if (args[0] !== "bridge-capacity") return f.exec(command, args);
      if (++probes === 2) {
        if (same === "alias") f.agents.push({ id: "manual", persistence: {
          provider: PROVIDER, sessionId: "encoded", metadata: { pluginProviderPersistence: { data: { sessionId: shared } } },
        } });
        else if (same) f.agents.push({ id: "manual", persistence: { provider: PROVIDER, sessionId: root } });
        else f.live(1, "claude");
      }
      return freeSlot();
    } });
    await watch.tick();
    await watch.close();
    assert.equal(probes, 2);
    assert.equal(f.imports.length, same ? 0 : 1);
  }
});

for (const shutdown of [true, false]) test(`locked recount releases on ${shutdown ? "shutdown" : "timeout"} without a late reservation`, { timeout: 4000 }, async () => {
  const f = await fixture();
  const root = f.root(owned, NOW - 1);
  const entered = Promise.withResolvers(), resume = Promise.withResolvers();
  const list = f.paseo.agents.list;
  let probes = 0;
  f.paseo.agents.list = async query => {
    if (probes === 2) { entered.resolve(); await resume.promise; }
    return list(query);
  };
  const watch = f.watch({ admission: true, scanMs: shutdown ? 30_000 : 100, exec: async (command, args) => {
    if (args[0] !== "bridge-capacity") return f.exec(command, args);
    probes++;
    return freeSlot();
  } });
  await entered.promise;
  if (!shutdown) await watch.tick();
  await watch.close();
  assert.equal((await restoreSessions(f, ["other"], () => ok({})))[0].state, "imported");
  resume.resolve();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(f.imports.length, 0);
  f.live(1999, "claude");
  const retry = managed(f, { free: 1 });
  await settle(retry);
  await retry.close();
  assert.deepEqual(f.imports.map(i => i.sessionId), [root]);
});

test("a watcher timeout followed by a plugin record leaves restore the last slot", async () => {
  const f = await fixture();
  const root = f.root(owned, NOW - 1);
  const dir = await history(f, 1998);
  let attempts = 0;
  f.threads = createThreads({ owner, home, exec: async (cmd, args) => {
    if (cmd !== "paseo") return f.exec(cmd, args);
    attempts++;
    return { code: -1, stdout: "", stderr: "timeout" };
  } });
  const watch = managed(f, { free: 1 });
  await watch.tick();
  await watch.close();
  assert.equal(attempts, 1);
  const handle = { version: 1, data: { sessionId: root } };
  await writeFile(join(dir, "plugin.json"), JSON.stringify({ persistence: {
    provider: PROVIDER, sessionId: `plugin:${JSON.stringify(handle)}`, metadata: { pluginProviderPersistence: handle },
  } }));
  assert.equal((await restoreSessions(f, ["other"], () => ok({})))[0].state, "imported");
});

test("failed CLI spawn leaves the last record retryable", async () => {
  const { run } = await import("./channels/server/activity.mjs");
  const f = await fixture();
  f.live(1999, "claude");
  f.root(owned, NOW - 1);
  let first = true;
  f.threads = createThreads({ owner, home, exec: async (cmd, args) => {
    if (cmd !== "paseo" || !first) return f.exec(cmd, args);
    first = false;
    return run(join(f.dir, "missing"), []);
  } });
  const watch = managed(f, { free: 1 });
  await watch.tick();
  assert.equal(f.imports.length, 0);
  f.clock += 60_000;
  await settle(watch);
  await watch.close();
  assert.equal(f.imports.length, 1);
});

test("fallback inbox import sees a native record created during its probe", async () => {
  const { createInboxPush } = await import("./channels/server/inbox.mjs");
  const f = await fixture();
  const dir = await history(f, 1999);
  let imports = 0;
  const push = createInboxPush({ admission: true, paseoHome: f.dir, delays: [], exec: async (command, args) => {
    if (command === "buzz") {
      await writeFile(join(dir, "native.json"), JSON.stringify({ provider: "claude" }));
      return freeSlot();
    }
    if (args[0] === "import") { imports++; return ok({ agentId: owned }); }
    return ok([]);
  } });
  await push({ mentioning_author: owner, mentioned_key: owner, preview: "", channel: owned });
  assert.equal(imports, 1);
});

test("a stalled final history read releases restore's lock without a late dispatch", { timeout: 3000 }, async () => {
  const { restore, LIMITS } = await import("./restore.mjs");
  const f = await fixture();
  const resume = Promise.withResolvers();
  let scans = 0, imports = 0;
  const [deferred] = await restore({
    admission: true, home: f.dir, paseoHome: f.dir, limits: { ...LIMITS, scanMs: 100 },
    providers: [{ id: "worker", sessions: [{ sessionId: "late" }] }],
    list: async () => ++scans === 2 ? resume.promise : [],
    exec: async command => {
      if (command === "buzz") return freeSlot();
      imports++;
      return ok({});
    },
  });
  assert.equal(deferred.state, "deadline");
  assert.equal(deferred.session.sessionId, "late");
  assert.equal((await restoreSessions(f, ["next"], () => ok({})))[0].state, "imported");
  resume.resolve([]);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(imports, 0);
});

test("spawn without pipes frees only a new claim and consumes the delayed error", async () => {
  const { EventEmitter } = await import("node:events");
  const { withImportLock } = await import("./channels/server/bridge-capacity.mjs");
  const activity = await import("./channels/server/activity.mjs");
  const restore = await import("./restore.mjs");
  const f = await fixture();
  const noPipes = () => {
    const child = new EventEmitter();
    process.nextTick(() => child.emit("error", new Error("EMFILE")));
    return child;
  };
  for (const launch of [noPipes, () => { throw new Error("spawn failed"); }]) {
    for (const run of [
      () => activity.run("paseo", [], 100, undefined, undefined, undefined, launch),
      () => restore.run("paseo", [], 100, undefined, launch),
    ]) {
      await withImportLock(f.dir, async claims => {
        assert.equal((await claims.dispatch(PROVIDER, "fresh", run)).notStarted, true);
        assert.equal(claims.reconcile([]), 0);
        await claims.dispatch(PROVIDER, "late", async () => ({ code: -1 }));
        await claims.dispatch(PROVIDER, "late", run);
        assert.equal(claims.reconcile([]), 1);
        assert.equal(claims.reconcile([`${PROVIDER}\0late`]), 0);
      });
    }
  }
  await new Promise(resolve => setImmediate(resolve));
});

test("restore sees an archived native record created during working directory resolution", async () => {
  const { restore, importCwd } = await import("./restore.mjs");
  const f = await fixture();
  const dir = await history(f, 1999);
  const entered = Promise.withResolvers(), resume = Promise.withResolvers();
  const calls = [];
  const pass = restore({
    admission: true, home: f.dir, paseoHome: f.dir,
    providers: [{ id: "worker", sessions: [{ sessionId: "retry", cwd: dir }] }],
    resolveCwd: async (...args) => {
      entered.resolve();
      await resume.promise;
      return importCwd(...args);
    },
    exec: async command => { calls.push(command); return freeSlot(); },
  });
  await entered.promise;
  assert.deepEqual(calls, []);
  await writeFile(join(dir, "native.json"), JSON.stringify({ provider: "claude", archivedAt: "2026-01-01" }));
  resume.resolve();
  assert.equal((await pass)[0].state, "imported");
  assert.deepEqual(calls, ["buzz", "paseo"]);
});

test("later restore lanes recount after the previous pair and a native writer commit", async () => {
  const { restore, failures } = await import("./restore.mjs");
  const f = await fixture();
  const dir = await history(f, 1997);
  const launched = [];
  const results = await restore({
    admission: true, home: f.dir, paseoHome: f.dir,
    providers: [{ id: "worker", sessions: ["first", "second", "waiting"].map(sessionId => ({ sessionId })) }],
    exec: async (command, args) => {
      if (command === "buzz") return ok({ free: 3, limit: 40, contention: owned });
      const sessionId = args.at(-1);
      launched.push(sessionId);
      if (sessionId === "first") await writeFile(join(dir, "native.json"), JSON.stringify({ persistence: { provider: "worker", sessionId: "waiting" } }));
      await writeFile(join(dir, sessionId + ".json"), JSON.stringify({ persistence: { provider: "worker", sessionId } }));
      return ok({});
    },
  });
  assert.deepEqual(launched, ["first", "second"]);
  assert.equal((await readdir(dir)).length, 2000);
  assert.equal(results[2].state, "known");
  assert.equal(failures(results).size, 0);
});

test("an independent native commit after dispatch can cross 2000 and automatic work continues", async () => {
  const f = await fixture();
  const dir = await history(f, 1999);
  const dispatched = Promise.withResolvers(), commit = Promise.withResolvers();
  const pass = restoreSessions(f, ["inflight"], async sessionId => {
    dispatched.resolve();
    await commit.promise;
    await writeFile(join(dir, "import.json"), JSON.stringify({ persistence: { provider: "worker", sessionId } }));
    return ok({});
  });
  await dispatched.promise;
  await writeFile(join(dir, "native.json"), JSON.stringify({ provider: "claude" }));
  commit.resolve();
  assert.equal((await pass)[0].state, "imported");
  assert.equal((await readdir(dir)).length, 2001);
  let launches = 0;
  assert.equal((await restoreSessions(f, ["later"], () => { launches++; return ok({}); }))[0].state, "imported");
  assert.equal(launches, 1);
});

test("incomplete records defer restore until the duplicate can be identified", async () => {
  const f = await fixture();
  const dir = await history(f, 1);
  const file = join(dir, "partial.json");
  let launches = 0;
  const attempt = () => restoreSessions(f, ["duplicate"], () => { launches++; return ok({}); });
  for (const text of ["{", "{}", " ".repeat(1024 * 1024 + 1)]) {
    await writeFile(file, text);
    await assert.rejects(attempt(), /incomplete Paseo history/);
  }
  await writeFile(file, JSON.stringify({ persistence: { provider: "worker", sessionId: "duplicate" } }));
  assert.equal((await attempt())[0].state, "known");
  assert.equal(launches, 0);
});

test("an incomplete final agent page leaves the root queued without a retry penalty", async () => {
  const f = await fixture();
  const root = f.root(owned, NOW - 1);
  const list = f.paseo.agents.list;
  let probes = 0;
  f.paseo.agents.list = query => probes === 2 ? { entries: [], pageInfo: { hasMore: true, nextCursor: "gap" } } : list(query);
  const watch = f.watch({ admission: true, exec: async (cmd, args) => {
    if (args[0] !== "bridge-capacity") return f.exec(cmd, args);
    probes++;
    return freeSlot();
  } });
  await watch.tick();
  assert.equal(f.imports.length, 0);
  assert.deepEqual(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work[root], { at: NOW - 1 });
  await settle(watch);
  await watch.close();
  assert.deepEqual(f.imports.map(i => i.sessionId), [root]);
});

test("cancellation during the last stat rejects even the inner scan without reading the file", async t => {
  const { agentRecords } = await import("./restore.mjs");
  const { default: fs } = await import("node:fs/promises");
  const { syncBuiltinESMExports } = await import("node:module");
  const f = await fixture();
  const dir = await history(f, 1);
  const { default: streams } = await import("node:fs");
  const originalStat = fs.stat, originalRead = streams.createReadStream;
  const last = join(dir, "0.json");
  let stop, size, reads = 0;
  t.mock.method(fs, "stat", async (file, ...args) => {
    if (file !== last) return originalStat(file, ...args);
    stop.abort();
    return { size };
  });
  t.mock.method(streams, "createReadStream", (file, ...args) => {
    if (file === last) reads++;
    return originalRead(file, ...args);
  });
  syncBuiltinESMExports();
  try {
    for (size of [64, 2 ** 21, 2 ** 32]) {
      stop = new AbortController();
      await assert.rejects(agentRecords(dir, readdir, stop.signal), { name: "AbortError" });
    }
    assert.equal(reads, 0);
  } finally {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  }
});

test("a stalled cwd resolver cannot block retry ticks or lose outstanding IDs", { timeout: 3000 }, async () => {
  const { restore, failures, LIMITS } = await import("./restore.mjs");
  const f = await fixture();
  const ids = ["stalled", "ready"];
  let probes = 0, launches = 0;
  const results = await restore({
    admission: true, home: f.dir, paseoHome: f.dir, limits: { ...LIMITS, deadlineMs: 150 },
    providers: [{ id: "worker", sessions: ids.map(sessionId => ({ sessionId, cwd: sessionId })) }],
    resolveCwd: cwd => cwd === "stalled" ? new Promise(() => {}) : f.dir,
    exec: async command => {
      if (command === "buzz") { probes++; return freeSlot(); }
      launches++;
      return ok({});
    },
  });
  assert.deepEqual(results.map(r => r.state), ["deadline", "deadline"]);
  assert.equal(probes, 0);
  assert.equal(launches, 0);
  const retry = failures(results).get("worker").sessions.map(s => s.sessionId);
  assert.deepEqual(retry, ids);
  assert.deepEqual((await restoreSessions(f, retry, () => ok({}))).map(r => r.state), ["imported", "imported"]);
});

test("a stalled capacity probe is killed at the restore deadline with its session retained", { timeout: 4000 }, async () => {
  const { restore, run, LIMITS } = await import("./restore.mjs");
  const { spawn } = await import("node:child_process");
  const f = await fixture();
  let child, timeout, completed, signal;
  const [result] = await restore({
    admission: true, home: f.dir, paseoHome: f.dir,
    providers: [{ id: "worker", sessions: [{ sessionId: "waiting" }] }],
    limits: { ...LIMITS, deadlineMs: 500 },
    exec: (command, args, ms, env, launch, stop) => {
      assert.equal(command, "buzz");
      timeout = ms;
      signal = stop;
      completed = run(process.execPath, ["-e", "setInterval(() => {}, 1000)"], 8000, env,
        (...args) => (child = spawn(...args)), stop);
      return completed;
    },
  });
  assert.equal(result.state, "deadline");
  assert.equal(result.session.sessionId, "waiting");
  assert.ok(timeout > 0 && timeout <= 500);
  assert.equal((await completed).code, -1);
  assert.ok(signal.aborted);
  assert.equal(child.signalCode, "SIGKILL");
});

function stalledProbe(entered, signal) {
  entered.resolve(signal);
  return new Promise(resolve => signal?.addEventListener("abort", () => resolve({ code: -1 }), { once: true }));
}

for (const stage of ["recount", "contention"]) test(`shutdown cancels stalled ${stage} probe`, { timeout: 4000 }, async () => {
  const f = await fixture();
  const root = f.root(owned, NOW - 1);
  const entered = Promise.withResolvers();
  f.threads = createThreads({ owner, home, exec: (cmd, args) =>
    cmd === "paseo" ? { code: 1, stdout: "", stderr: "provider exited" } : f.exec(cmd, args) });
  let probes = 0;
  const watch = f.watch({ admission: true, exec: (cmd, args, timeout, signal) => {
    if (args[0] !== "bridge-capacity") return f.exec(cmd, args);
    return ++probes === (stage === "recount" ? 2 : 3) ? stalledProbe(entered, signal) : freeSlot();
  } });
  const signal = await entered.promise;
  assert.ok(signal);
  await watch.close();
  assert.ok(signal.aborted);
  assert.deepEqual(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work[root], { at: NOW - 1 });
});

test("shutdown cancels stalled inbox fallback probe", { timeout: 4000 }, async () => {
  const { createInboxPush } = await import("./channels/server/inbox.mjs");
  const stop = new AbortController();
  const entered = Promise.withResolvers();
  const push = createInboxPush({ admission: true, signal: stop.signal, delays: [], exec: (cmd, args, timeout, signal) =>
    args[0] === "bridge-capacity" ? stalledProbe(entered, signal) : ok([]) });
  const pending = push({});
  assert.equal(await entered.promise, stop.signal);
  stop.abort();
  await assert.rejects(pending, /inbox session import failed/);
});

test("startup skips an unreadable record but admission still requires complete history", async t => {
  const { adaptThreadRecords } = await import("./channels/server/thread-records.mjs");
  const { default: childProcess } = await import("node:child_process");
  const { default: fs } = await import("node:fs");
  const { syncBuiltinESMExports } = await import("node:module");
  const f = await fixture();
  const dir = await history(f, 1);
  const other = join(dir, "0.json");
  const original = await readFile(other);
  const thread = join(dir, "thread.json");
  await writeFile(thread, JSON.stringify({ provider: PROVIDER, persistence: { provider: PROVIDER, sessionId: hex(42) } }));
  const open = fs.createReadStream;
  const reads = [];
  const fork = childProcess.fork;
  t.mock.method(childProcess, "fork", (...args) => {
    const reader = fork(...args);
    const send = reader.send.bind(reader);
    reader.send = file => {
      reads.push(file);
      return send(file === other ? join(dir, "absent") : file);
    };
    return reader;
  });
  // Admission still reads in-process.
  t.mock.method(fs, "createReadStream", (file, options) => {
    return open(file === other ? join(dir, "absent") : file, options);
  });
  syncBuiltinESMExports();
  try {
    await adaptThreadRecords(f.dir, true);
    assert.match(JSON.parse(await readFile(thread)).persistence.sessionId, /^plugin:/);
    reads.length = 0;
    await adaptThreadRecords(f.dir, true);
    assert.deepEqual(reads, [other]);
    await assert.rejects(restoreSessions(f, ["waiting"], () => assert.fail("unexpected import")), /incomplete Paseo history/);
  } finally {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  }
  assert.deepEqual(await readFile(other), original);
  await writeFile(other, JSON.stringify({ provider: PROVIDER, persistence: { provider: PROVIDER, sessionId: hex(43) } }));
  await adaptThreadRecords(f.dir, true);
  assert.match(JSON.parse(await readFile(other)).persistence.sessionId, /^plugin:/);
  await adaptThreadRecords(f.dir, false);
  assert.equal(JSON.parse(await readFile(thread)).persistence.sessionId, hex(42));
});

test("thread conversion resumes in order and rollback invalidates partial progress", async () => {
  const { adaptThreadRecords } = await import("./channels/server/thread-records.mjs");
  const f = await fixture();
  const dir = await history(f, 1);
  const files = ["0.json", "1.json"].map(name => join(dir, name));
  const ids = [hex(42), hex(43)];
  for (const [i, file] of files.entries()) {
    await writeFile(file, JSON.stringify({ provider: PROVIDER, persistence: { provider: PROVIDER, sessionId: ids[i] } }));
  }
  const handles = () => Promise.all(files.map(async file => JSON.parse(await readFile(file)).persistence.sessionId));
  const step = plugin => adaptThreadRecords(f.dir, plugin, { batch: 1 });
  await assert.rejects(step(true), /paused/);
  assert.match((await handles())[0], /^plugin:/);
  assert.equal((await handles())[1], ids[1]);
  await step(true);
  const rich = await handles();
  for (const id of rich) assert.match(id, /^plugin:/);
  await step(true); // An unchanged mode skips enumeration even with a one-file budget.
  await assert.rejects(step(false), /paused/);
  await adaptThreadRecords(f.dir, true);
  assert.deepEqual(await handles(), rich);
  await adaptThreadRecords(f.dir, false);
  assert.deepEqual(await handles(), ids);
});

test("a stalled record is retried and interrupted discovery resumes at the next directory", async t => {
  const { adaptThreadRecords } = await import("./channels/server/thread-records.mjs");
  const { default: childProcess } = await import("node:child_process");
  const { default: promises } = await import("node:fs/promises");
  const { syncBuiltinESMExports } = await import("node:module");
  const f = await fixture();
  const dir = await history(f, 1);
  const stalled = join(dir, "a.json");
  await promises.rename(join(dir, "0.json"), stalled);
  const nested = join(dir, "project");
  await promises.mkdir(nested);
  const thread = join(nested, "thread.json");
  await writeFile(thread, JSON.stringify({ provider: PROVIDER, persistence: { provider: PROVIDER, sessionId: hex(44) } }));
  const fork = childProcess.fork;
  const listed = [];
  const originalList = promises.readdir;
  t.mock.method(promises, "readdir", (name, options) => {
    listed.push(name);
    return originalList(name, options);
  });
  t.mock.method(childProcess, "fork", (module, args, options) => fork(module, args, {
    ...options, execArgv: ["--import", new URL("./test-fixtures/hold-thread-read.mjs", import.meta.url).href],
  }));
  const watchdog = setTimeout(() => assert.fail("stalled read did not abort"), 3000);
  syncBuiltinESMExports();
  try {
    await assert.rejects(adaptThreadRecords(f.dir, true, { batch: 1, readMs: 750 }), /paused/);
    assert.ok(await readFile(stalled + ".held", "utf8"));
    await adaptThreadRecords(f.dir, true);
    assert.deepEqual(listed, [dir, nested]);
    assert.match(JSON.parse(await readFile(thread)).persistence.sessionId, /^plugin:/);
  } finally {
    clearTimeout(watchdog);
    t.mock.restoreAll();
    syncBuiltinESMExports();
  }
  await adaptThreadRecords(f.dir, true);
  assert.deepEqual(JSON.parse(await readFile(stalled)), { provider: "claude" });
});

test("unreaped readers cap startup work and late replies cannot change the checkpoint", async t => {
  const { adaptThreadRecords } = await import("./channels/server/thread-records.mjs");
  const { default: childProcess } = await import("node:child_process");
  const { syncBuiltinESMExports } = await import("node:module");
  const { EventEmitter } = await import("node:events");
  const f = await fixture();
  const dir = await history(f, 3);
  const marker = join(f.dir, ".buzz-thread-conversion-v1");
  const readers = [];
  t.mock.method(childProcess, "fork", () => {
    const child = Object.assign(new EventEmitter(), {
      exitCode: null, signalCode: null, unref() {},
      send() {
        if (readers.length === 2) readers[0].emit("message", { source: '{"provider":"claude"}' });
      },
      kill(signal) { assert.equal(signal, "SIGKILL"); },
    });
    readers.push(child);
    return child;
  });
  syncBuiltinESMExports();
  try {
    await assert.rejects(adaptThreadRecords(f.dir, true, { readMs: 10 }), /readers still exiting/);
    assert.equal(readers.length, 2);
    const saved = await readFile(marker, "utf8");
    assert.deepEqual(JSON.parse(saved).retry, ["0.json", "1.json"]);
    assert.deepEqual(JSON.parse(saved).files, ["2.json"]);
    for (const child of readers) {
      assert.equal(child.listenerCount("message"), 0);
      child.emit("message", { source: JSON.stringify({ provider: PROVIDER, persistence: { provider: PROVIDER, sessionId: hex(42) } }) });
    }
    assert.equal(await readFile(marker, "utf8"), saved);
    assert.deepEqual(JSON.parse(await readFile(join(dir, "0.json"))), { provider: "claude" });

    // On a completed migration, saturated retries must not prevent startup.
    for (const child of readers.splice(0)) child.emit("close");
    const retry = ["2.json", "1.json", "0.json"];
    await writeFile(marker, JSON.stringify({ plugin: true, done: true, files: [], dirs: [], retry }));
    await adaptThreadRecords(f.dir, true, { readMs: 10 });
    assert.equal(readers.length, 2);
    const deferred = JSON.parse(await readFile(marker, "utf8"));
    assert.equal(deferred.done, true);
    assert.deepEqual(deferred.retry, ["1.json", "0.json", "2.json"]);
  } finally {
    for (const child of readers) child.emit("close");
    t.mock.restoreAll();
    syncBuiltinESMExports();
  }
  await adaptThreadRecords(f.dir, true);
  await adaptThreadRecords(f.dir, true);
  assert.deepEqual(JSON.parse(await readFile(marker, "utf8")).retry, []);
});

test("three member instances discover shared conversations without mentions, even across reconnect", async () => {
  const team = { channel: shared, name: "Engineering", directory: `@${shared}`, can_post: true };
  const authorized = new Set([owner, alice, bob]);
  const clients = await Promise.all([owner, alice, bob, hex(9)].map(async member => {
    const f = await fixture({ viewer: member, listing: () => ({ workspaces: [], shared: authorized.has(member) ? [team] : [] }) });
    return { member, f };
  }));
  const source = clients[0].f;
  source.root(shared, NOW - 4, owner);
  source.events[shared].at(-1).content = "[order-up-worker run=sample role=implement] private job";
  const channelRoot = source.root(shared, NOW - 3, owner);
  const agentRoot = source.root(shared, NOW - 2, owner);
  source.events[shared].push({ id: hex(800), pubkey: hex(801), kind: 9, created_at: NOW - 1,
    content: "Synthetic agent reply", tags: [["h", shared], ["e", agentRoot, "", "reply"]] });
  const pass = async () => Promise.all(clients.map(async ({ f }) => {
    f.events[shared] = source.events[shared];
    const watch = f.watch();
    await settle(watch);
    await watch.close();
  }));
  await pass();
  source.events[shared].push({ id: hex(802), pubkey: bob, kind: 9, created_at: NOW,
    content: "Follow-up", tags: [["h", shared], ["e", channelRoot, "", "reply"]] });
  await pass();
  for (const { member, f } of clients) {
    assert.deepEqual(f.imports.map(i => i.sessionId).sort(), authorized.has(member) ? [channelRoot, agentRoot] : []);
    assert.ok(f.imports.every(i => i.cwd === home + "/workspaces/" + team.directory));
    assert.ok(!f.calls.some(call => /messages send|paseo run/.test(call)));
  }
  authorized.delete(bob);
  const before = clients[2].f.reads.length;
  source.root(shared, NOW, owner);
  await pass();
  assert.equal(clients[2].f.reads.length, before);
  assert.equal(clients[3].f.reads.length, 0);
  assert.deepEqual(clients.map(({ f }) => f.imports.length), [3, 3, 2, 0]);
});

test("managed recount resumes beyond one slice with free capacity and never imports twice", async () => {
  const f = await fixture();
  f.live(10001, "claude");
  const root = f.root(owned, NOW - 1);
  const capacity = { free: 0 };
  const watch = managed(f, capacity);
  await settle(watch);
  assert.equal(f.imports.length, 0);
  capacity.free = 2;
  await watch.tick();
  assert.equal(f.imports.length, 0);
  await settle(watch);
  await watch.close();
  assert.deepEqual(f.imports.map(i => i.sessionId), [root]);
});

test("an unconfirmed root survives restart and is dispatched again when its retry is due", async () => {
  const f = await fixture();
  const root = f.root(owned, NOW - 1);
  let attempts = 0;
  f.threads = createThreads({ owner, home, exec: (command, args) => {
    if (command !== "paseo") return f.exec(command, args);
    attempts++;
    return { code: -1, stderr: "timeout" };
  } });
  const first = managed(f, { free: 40 });
  await first.tick();
  await first.close();
  f.clock += 3600_000;
  const restarted = managed(f, { free: 40 });
  await settle(restarted);
  await restarted.close();
  assert.equal(attempts, 2);
  assert.ok(JSON.parse(await readFile(f.stateFile, "utf8")).channels[owned].work[root]);
});

for (const free of [1, 40]) test(`one failed import neither stalls other roots and channels nor bans its retry (${free} free)`, async () => {
  const f = await fixture({ listing: () => ({
    workspaces: [{ slug: "pay", directory: "pay", channel: owned }],
    shared: [{ channel: shared, name: "Team", directory: `@${shared}`, can_post: false }],
  }) });
  const failing = f.root(owned, NOW - 1), older = f.root(owned, NOW - 2), elsewhere = f.root(shared, NOW - 3);
  let ready = false;
  const attempts = [];
  f.threads = createThreads({ owner, home, exec: async (command, args) => {
    if (command !== "paseo") return f.exec(command, args);
    if (args.at(-1).includes(failing)) {
      attempts.push(f.clock);
      if (!ready) return { code: 1, stdout: "", stderr: "provider not ready" };
    }
    return f.exec(command, args);
  } });
  const watch = managed(f, { free });
  await settle(watch);
  // With one slot the uncertain reservation holds it; with more, others proceed.
  assert.deepEqual(f.imports.map(entry => entry.sessionId), free === 1 ? [] : [older, elsewhere]);
  assert.equal(attempts.length, 1);
  ready = true;
  f.clock += RETRY_MS[0];
  await settle(watch);
  await settle(watch);
  await watch.close();
  assert.equal(attempts.length, 2);
  assert.deepEqual(f.imports.map(entry => entry.sessionId).sort(), [failing, older, elsewhere].sort());
  const { withImportLock } = await import("./channels/server/bridge-capacity.mjs");
  await withImportLock(f.dir, claims => assert.equal(claims.reconcile([]), 0));
});

test("an unconfirmed inbox or restore import is dispatched again once the daemon recovers", async () => {
  const { createInboxPush } = await import("./channels/server/inbox.mjs");
  const { withImportLock } = await import("./channels/server/bridge-capacity.mjs");
  for (const free of [1, 40]) {
    const f = await fixture();
    let launches = 0;
    const agentId = "11111111-1111-4111-8111-111111111111";
    const push = createInboxPush({ admission: true, paseoHome: f.dir, home: f.dir, delays: [1], exec: async (command, args) => {
      if (command === "buzz") return ok({ free, limit: 40, contention: owned });
      if (args[1] === "ls") return ok([]);
      if (args[1] === "send") return ok({});
      return ++launches === 1 ? { code: 1, stdout: "", stderr: "daemon not ready" } : ok({ agentId });
    } });
    await push({ mentioning_author: owner, mentioned_key: owner, channel: owned, preview: "hello" });
    assert.equal(launches, 2);
    await withImportLock(f.dir, claims => assert.equal(claims.reconcile([]), 0));

    const restored = await fixture();
    let dispatched = 0;
    const run = () => restoreSessions(restored, ["lost"], () => ++dispatched === 1 ? { code: 1 } : ok({}));
    assert.equal((await run())[0].state, "import_failed");
    assert.equal((await run())[0].state, "imported");
    assert.equal(dispatched, 2);
  }
});

test("a background worker found later releases another root's lost reservation", async () => {
  const f = await fixture();
  const { withImportLock } = await import("./channels/server/bridge-capacity.mjs");
  const lost = hex(777);
  await withImportLock(f.dir, claims => claims.dispatch(PROVIDER, lost, async () => ({ code: -1 })));
  f.agents.push({ id: "worker", cwd: "/x", archivedAt: null, background: true, metadata: {},
    persistence: { provider: "claude", sessionId: lost } });
  f.root(owned, NOW - 1);
  const watch = managed(f, { free: 2 });
  await settle(watch);
  await watch.close();
  await withImportLock(f.dir, claims => assert.equal(claims.reconcile([]), 0));
});

test("a census whose stats alone exceed one deadline resumes and sees later rewrites", async () => {
  const { agentRecords } = await import("./restore.mjs");
  const { readdir, mkdir, writeFile, rename, stat } = await import("node:fs/promises");
  const f = await fixture();
  const dir = `${f.dir}/stats`;
  await mkdir(`${dir}/project`, { recursive: true });
  const record = sessionId => JSON.stringify({ provider: "native", persistence: { provider: "native", sessionId } });
  for (let i = 0; i < 2_000; i++) await writeFile(`${dir}/project/${i}.json`, record(`s${i}`));
  await new Promise(resolve => setTimeout(resolve, 100));
  const stats = [];
  const reader = {
    stat: async file => { stats.push(file); await new Promise(resolve => setTimeout(resolve, 5)); return stat(file, { bigint: true }); },
    source: file => readFile(file, "utf8"),
  };
  const scan = () => agentRecords(dir, readdir, AbortSignal.timeout(250), undefined, undefined, reader);
  let records, slices = 0, rewritten;
  while (!records) {
    assert.ok(++slices < 20, "the census must make progress");
    try { records = await scan(); }
    catch (error) { assert.equal(error.name, "TimeoutError"); }
    await new Promise(resolve => setTimeout(resolve, 50));
    if (!rewritten) {
      // An already verified record changes between slices.
      rewritten = stats[0];
      await writeFile(`${dir}/project/tmp`, record("switched"));
      await rename(`${dir}/project/tmp`, rewritten);
      await new Promise(resolve => setTimeout(resolve, 100));
    }
  }
  assert.ok(slices > 2, `${slices} slices`);
  assert.equal(records.total, 2_000);
  assert.equal(records.sessions.size, 2_000);
  assert.ok(records.sessions.has("native\0switched"), "a verified row is read again after its rewrite");
  assert.ok(stats.length <= 2_000 + 16 * slices + 1, `${stats.length} stats`);
  // A completed census ends the round: the next one stats every file again.
  stats.length = 0;
  await agentRecords(dir, readdir, undefined, undefined, undefined, reader);
  assert.equal(stats.length, 2_000);
});

test("rewriting a record during the census is not a change; adding one is", async () => {
  const { agentRecords } = await import("./restore.mjs");
  const { readdir, mkdir, writeFile, rename, stat } = await import("node:fs/promises");
  const f = await fixture();
  for (const [change, ok_] of [["rewrite", true], ["add", false]]) {
    const dir = `${f.dir}/${change}`;
    await mkdir(`${dir}/project`, { recursive: true });
    const text = JSON.stringify({ provider: "native" });
    for (let i = 0; i < 40; i++) await writeFile(`${dir}/project/${i}.json`, text);
    let done = false;
    const scan = agentRecords(dir, readdir, undefined, undefined, undefined, {
      stat: file => stat(file, { bigint: true }),
      source: async file => {
        if (!done) {
          done = true;
          await writeFile(`${dir}/project/tmp`, text);
          await rename(`${dir}/project/tmp`, `${dir}/project/${change === "add" ? "new" : "0"}.json`);
        }
        return text;
      },
    });
    if (ok_) assert.equal((await scan).total, 40);
    else await assert.rejects(scan, /history changed/);
  }
});

test("a running agent does not invalidate an uninterrupted multi-page recount", async () => {
  const f = await fixture();
  f.live(2085, "claude");
  const root = f.root(owned, NOW - 1);
  const list = f.paseo.agents.list;
  let calls = 0;
  f.paseo.agents.list = async query => {
    const running = f.agents[0];
    Object.assign(running, { updatedAt: String(++calls), status: "running", lastUserMessageAt: String(calls),
      activeTurn: { turnId: String(calls) } });
    // Recency order: the head reshuffles, and an already searched session moves up.
    [f.agents[0], f.agents[1]] = [f.agents[1], f.agents[0]];
    if (query.page.cursor === "200") f.agents.unshift(...f.agents.splice(150, 1));
    return list(query);
  };
  const watch = managed(f, { free: 40 });
  await settle(watch);
  await watch.close();
  assert.deepEqual(f.imports.map(entry => entry.sessionId), [root]);
});
