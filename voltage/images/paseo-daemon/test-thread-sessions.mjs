// How a thread open finds its session: unarchived agents first, then only the
// records naming its handles, with Paseo's import guard deciding the rest.
import assert from "node:assert/strict";
import { chmod, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import { createThreads } from "./channels/server/threads.mjs";
import { createSessionRecords } from "./channels/server/session-records.mjs";
import { THREAD_KEY } from "./channels/shared/handoffs.mjs";
import { CHANNEL_KEY, PROVIDER, importId } from "./channels/shared/threads.mjs";
import { fakeRecords } from "./test-fixtures/session-records.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const owner = hex(1), root = hex(2), moved = hex(3);
const channel = "11111111-1111-4111-8111-111111111111", other = "22222222-2222-4222-8222-222222222222";
const alias = "33333333-3333-4333-8333-333333333333";
const link = (id = root, where = channel) => `buzz://message?channel=${where}&id=${id}`;
const ok = (value) => ({ code: 0, stdout: JSON.stringify(value), stderr: "" });
const ARCHIVED = "2026-01-01T00:00:00Z";
const agent = (id, sessionId, extra = {}) => ({ id, provider: PROVIDER, cwd: `/cwd/${id}`, archivedAt: null, metadata: {},
  persistence: { provider: PROVIDER, sessionId }, ...extra });
const history = (count, archived) => Array.from({ length: count }, (_, i) => ({ id: `n${i}`, provider: "claude",
  archivedAt: i < archived ? ARCHIVED : null, persistence: { provider: "claude", sessionId: `s${i}` } }));

/** A daemon whose import guard is Paseo's: one unarchived record per handle. */
function daemon(agents = [], { tag, commit } = {}) {
  const state = { agents, imports: [], lists: 0, marked: [] };
  state.exec = async (command, args) => {
    if (command === "paseo") {
      const sessionId = args.at(-1), cwd = args[args.indexOf("--cwd") + 1];
      state.imports.push({ sessionId, cwd });
      await new Promise((resolve) => setTimeout(resolve, 5));
      const matches = state.agents.filter((row) => row.persistence?.sessionId === sessionId && row.persistence.provider === PROVIDER);
      if (matches.some((row) => !row.archivedAt)) return { code: 1, stderr: JSON.stringify({ error: {
        code: "AGENT_IMPORT_FAILED", message: `Provider session is already imported: ${sessionId}` } }) };
      const revived = matches[0];
      if (revived) { revived.archivedAt = null; return ok({ agentId: revived.id }); }
      const id = `new-${state.imports.length}`;
      state.agents.push(agent(id, sessionId, { cwd }));
      return commit ? commit() : ok({ agentId: id });
    }
    const line = args.join(" ");
    if (line.startsWith("paseo workspace list")) return ok({ workspaces: [{ slug: "p", directory: "p", channel }], shared: [] });
    if (line.startsWith("--format json messages thread")) {
      const id = args[args.indexOf("--event") + 1];
      return ok([{ id, pubkey: owner, kind: 9, content: "x", created_at: 1,
        tags: [["h", channel], ...(tag && id === root ? [["d", `buzz-acp:${tag}`]] : [])] }]);
    }
    if (line === "--format compact users get") return ok([]);
    throw new Error(`unexpected ${line}`);
  };
  state.paseo = { agents: {
    async list({ filter, sort, page }) {
      state.lists += 1;
      assert.equal(filter.includeArchived, false);
      assert.equal(filter.includeBackground, true);
      assert.deepEqual(sort, [{ key: "created_at", direction: "asc" }]);
      const live = state.agents.filter((row) => !row.archivedAt);
      const start = Number(page.cursor ?? 0), end = start + page.limit;
      return { entries: live.slice(start, end).map((row) => ({ agent: structuredClone(row) })),
        pageInfo: { hasMore: end < live.length, nextCursor: end < live.length ? String(end) : null } };
    },
    ref: (id) => ({
      timeline: { refetch: async () => ({ agent: state.agents.find((row) => row.id === id), entries: [] }) },
      refresh: async () => ({ agent: structuredClone(state.agents.find((row) => row.id === id)) }),
      archive: async () => { state.agents.find((row) => row.id === id).archivedAt = ARCHIVED; },
      setMetadata: async (patch) => { state.marked.push(id); Object.assign(state.agents.find((row) => row.id === id).metadata, patch); },
    }),
  } };
  state.open = () => createThreads({ owner, exec: state.exec, home: "/home/paseo", records: fakeRecords(() => state.agents) });
  state.threads = state.open();
  return state;
}
const open = (f, id = root) => f.threads.open({ channel, root: id }, f.paseo);
const refused = async (f, message) => {
  await assert.rejects(open(f), message);
  assert.deepEqual([f.imports, f.marked], [[], []]);
};

for (const total of [1999, 2000, 2001, 2085, 10_001]) test(`${total} mostly archived records open a missing and a live thread`, async () => {
  const f = daemon(history(total, Math.floor(total * 0.75)));
  assert.equal((await open(f)).imported, true);
  f.agents.push(agent("late", moved));
  assert.deepEqual(await open(f, moved), { agentId: "late", imported: false });
  assert.equal(f.imports.length, 1);
});

test("more than 2,000 live sessions are all searched", async () => {
  const f = daemon([...history(2500, 0), agent("late", root)]);
  assert.deepEqual(await open(f), { agentId: "late", imported: false });
  assert.equal(f.lists, 13);
  assert.equal((await open(f, moved)).imported, true);
});

test("a live match wins over an archived alias", async () => {
  const f = daemon([agent("old", alias, { archivedAt: ARCHIVED }), agent("live", root)], { tag: alias });
  assert.deepEqual(await open(f), { agentId: "live", imported: false });
  const g = daemon([agent("old", root, { archivedAt: ARCHIVED }), agent("live", alias)], { tag: alias });
  assert.deepEqual(await open(g), { agentId: "live", imported: false });
});

test("an archived-only session is revived at its own cwd, and only by Open", async () => {
  const f = daemon([agent("old", root, { archivedAt: ARCHIVED })]);
  assert.deepEqual(await f.threads.importNew({ channel, root }, f.paseo), { agentId: "old", imported: false, archived: true });
  assert.deepEqual(f.imports, []);
  assert.equal((await open(f)).agentId, "old");
  assert.deepEqual(f.imports, [{ sessionId: root, cwd: "/cwd/old" }]);
});

test("an archived session that moved, or belongs to another channel, is never revived", async () => {
  for (const metadata of [{ [THREAD_KEY]: link(moved) }, { [CHANNEL_KEY]: other }, { [THREAD_KEY]: link(root, other) }]) {
    const stray = agent("stray", root, { archivedAt: ARCHIVED, metadata });
    await refused(daemon([stray]), /moved to another thread/);
    // Paseo would choose either archived record, so a good one does not help.
    await refused(daemon([agent("good", root, { archivedAt: ARCHIVED }), stray]), /moved to another thread/);
  }
});

test("without injected records, Open checks the records on disk", async (t) => {
  const home = await mkdtemp(path.join(tmpdir(), "thread-records-"));
  const previous = process.env.PASEO_HOME;
  delete process.env.PASEO_HOME;
  t.after(async () => {
    if (previous !== undefined) process.env.PASEO_HOME = previous;
    await rm(home, { recursive: true, force: true });
  });
  const stray = agent("stray", root, { archivedAt: ARCHIVED, metadata: { [THREAD_KEY]: link(moved) } });
  await mkdir(path.join(home, ".paseo", "agents", "project"), { recursive: true });
  await writeFile(path.join(home, ".paseo", "agents", "project", "stray.json"), JSON.stringify(stray));
  const f = daemon([stray]);
  f.threads = createThreads({ owner, exec: f.exec, home });
  await refused(f, /moved to another thread/);
});

test("a live session of another channel is not disclosed or duplicated", async () => {
  await refused(daemon([agent("there", root, { metadata: { [CHANNEL_KEY]: other } })]), /moved to another thread/);
});

test("managed background work is not revived or duplicated", async () => {
  for (const archivedAt of [null, ARCHIVED]) {
    const f = daemon([agent("job", root, { archivedAt, labels: { "order-up.run": "1" } })]);
    await refused(f, /background Order Up worker/);
    assert.equal((await f.threads.importNew({ channel, root }, f.paseo)).background, true);
  }
});

test("a repeated cursor or a shutdown refuses without importing", async () => {
  const f = daemon();
  f.paseo.agents.list = async () => ({ entries: [], pageInfo: { hasMore: true, nextCursor: "same" } });
  await refused(f, /did not advance/);
  const g = daemon();
  g.paseo.agents.list = () => new Promise(() => {});
  const pending = assert.rejects(open(g), /stopping/);
  await new Promise((resolve) => setTimeout(resolve, 10));
  g.threads.close();
  await pending;
  assert.deepEqual(g.imports, []);
});

test("a session that unarchives during the search is retried, not duplicated", async () => {
  const f = daemon([agent("old", alias, { archivedAt: ARCHIVED })], { tag: alias });
  const list = f.paseo.agents.list;
  f.paseo.agents.list = async (query) => { const page = await list(query); f.agents[0].archivedAt = null; return page; };
  await refused(f, /did not list/);
  f.paseo.agents.list = list;
  assert.deepEqual(await open(f), { agentId: "old", imported: false });
});

test("concurrent opens and a separate importer end with one session", async () => {
  const f = daemon(history(2085, 1544));
  const second = f.open();
  const results = await Promise.all([open(f), open(f), f.threads.importNew({ channel, root }, f.paseo),
    second.open({ channel, root }, f.paseo)]);
  assert.equal(new Set(results.map((result) => result.agentId)).size, 1);
  assert.equal(f.agents.filter((row) => row.persistence.sessionId === root).length, 1);
});

test("a plugin restart during an import finds the committed session", async () => {
  const f = daemon([], { commit: () => ({ code: -1, stderr: "" }) });
  assert.equal((await open(f)).agentId, "new-1");
  f.threads = f.open();
  assert.deepEqual(await open(f), { agentId: "new-1", imported: false });
  assert.equal(f.imports.length, 1);
});

test("a guard refusal for a session that moved meanwhile opens nothing", async () => {
  const f = daemon();
  const exec = f.exec;
  f.exec = async (command, args) => {
    if (command === "paseo") f.agents.push(agent("raced", root, { metadata: { [THREAD_KEY]: link(moved) } }));
    return exec(command, args);
  };
  f.threads = f.open();
  await assert.rejects(open(f), /moved to another thread/);
});

test("a session that appears before the guard refuses gets the normal checks", async () => {
  const cases = [
    [{ labels: { "order-up.run": "1" }, metadata: { [CHANNEL_KEY]: other } }, /moved to another thread/],
    [{ labels: { "order-up.run": "1" } }, /background Order Up worker/],
    [{ metadata: { [CHANNEL_KEY]: other } }, /moved to another thread/],
    [{ metadata: { [CHANNEL_KEY]: other, [THREAD_KEY]: link() } }, /moved to another thread/],
  ];
  for (const [extra, message] of cases) {
    const f = daemon();
    const exec = f.exec;
    f.exec = async (command, args) => {
      if (command === "paseo") f.agents.push(agent("raced", root, structuredClone(extra)));
      return exec(command, args);
    };
    f.threads = f.open();
    await assert.rejects(open(f), message);
    assert.deepEqual(f.marked, []);
  }
});

test("an archived session of this thread marked with another channel is not revived", async () => {
  await refused(daemon([agent("old", root, { archivedAt: ARCHIVED, metadata: { [THREAD_KEY]: link(), [CHANNEL_KEY]: other } })]),
    /moved to another thread/);
});

test("a raw handle equal to the plugin import id counts as this session", async (t) => {
  const previous = process.env.BUZZ_PASEO_PLUGIN_PROVIDERS;
  process.env.BUZZ_PASEO_PLUGIN_PROVIDERS = "1";
  const dir = await mkdtemp(path.join(tmpdir(), "raw-handle-"));
  t.after(async () => {
    if (previous === undefined) delete process.env.BUZZ_PASEO_PLUGIN_PROVIDERS;
    else process.env.BUZZ_PASEO_PLUGIN_PROVIDERS = previous;
    await rm(dir, { recursive: true, force: true });
  });
  for (const field of ["sessionId", "nativeHandle"]) {
    const stray = agent("stray", "unrelated", { archivedAt: ARCHIVED, metadata: { [THREAD_KEY]: link(moved) } });
    stray.persistence[field] = importId(root);
    await writeFile(path.join(dir, "stray.json"), JSON.stringify(stray));
    assert.deepEqual((await createSessionRecords(dir)([root], link())).map((row) => row.id), ["stray"]);
    await refused(daemon([stray]), /moved to another thread/);
  }
});

test("records on disk: only matching ones are returned, and an unknown answer refuses", async (t) => {
  const dir = await mkdtemp(path.join(tmpdir(), "session-records-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const nested = path.join(dir, "agents", "cwd");
  await mkdir(nested, { recursive: true });
  const find = createSessionRecords(path.join(dir, "agents"));
  assert.deepEqual(await createSessionRecords(path.join(dir, "missing"))([root], link()), []);
  await Promise.all(history(2085, 1544).map((row) => writeFile(path.join(nested, `${row.id}.json`), JSON.stringify(row))));
  await writeFile(path.join(nested, "mine.json"), JSON.stringify(agent("mine", root, { archivedAt: ARCHIVED })));
  await writeFile(path.join(nested, "threaded.json"), JSON.stringify(agent("threaded", "x", { metadata: { [THREAD_KEY]: link() } })));
  await writeFile(path.join(nested, "junk.json"), "{ not json");
  assert.deepEqual((await find([root], link())).map((row) => row.id).sort(), ["mine", "threaded"]);
  // Concurrent callers see records written before they asked.
  const first = find([moved], link(moved));
  await writeFile(path.join(nested, "added.json"), JSON.stringify(agent("added", moved)));
  const second = find([moved], link(moved));
  await first;
  assert.deepEqual((await second).map((row) => row.id), ["added"]);
  await writeFile(path.join(nested, "junk.json"), `{ "sessionId": "${root}"`);
  await assert.rejects(find([root], link()), /could not read Paseo agent record junk\.json; retry/);
  await rm(path.join(nested, "junk.json"));
  if (process.getuid() !== 0) {
    await chmod(path.join(nested, "n0.json"), 0);
    await writeFile(path.join(nested, "added.json"), JSON.stringify(agent("added", moved)));
    const fresh = createSessionRecords(path.join(dir, "agents"));
    await assert.rejects(fresh([root], link()), /could not read Paseo agent record n0\.json/);
  }
});

// Paseo revives whichever archived record holds the handle when the import runs.
const revivedLate = async (stray, seeded = []) => {
  const f = daemon(seeded.map((row) => structuredClone(row)));
  const exec = f.exec;
  f.exec = async (command, args) => {
    if (command === "paseo") f.agents.unshift(structuredClone(stray));
    return exec(command, args);
  };
  f.threads = f.open();
  return f;
};

test("an import that revives another thread's or channel's record is undone and refused", async () => {
  const good = agent("good", root, { archivedAt: ARCHIVED, metadata: { [THREAD_KEY]: link(), [CHANNEL_KEY]: channel } });
  for (const metadata of [{ [CHANNEL_KEY]: other }, { [THREAD_KEY]: link(moved) }, { [THREAD_KEY]: link(), [CHANNEL_KEY]: other }]) {
    for (const seeded of [[], [good]]) {
      const f = await revivedLate(agent("stray", root, { archivedAt: ARCHIVED, metadata }), seeded);
      await assert.rejects(open(f), /moved to another thread/);
      assert.deepEqual(f.marked, []);
      assert.ok(f.agents.find((row) => row.id === "stray").archivedAt, "re-archived");
      assert.deepEqual(f.agents.find((row) => row.id === "stray").metadata, metadata);
    }
  }
});

test("retry after a missing confirmation cannot adopt a foreign exact handle", async () => {
  const metadata = { [THREAD_KEY]: link(), [CHANNEL_KEY]: other };
  const f = await revivedLate(agent("stray", root, { archivedAt: ARCHIVED, metadata }));
  const ref = f.paseo.agents.ref;
  f.paseo.agents.ref = (id) => ({ ...ref(id), refresh: async () => null });
  await assert.rejects(open(f), /Could not confirm the imported session. Retry/);
  f.paseo.agents.ref = ref;
  await assert.rejects(open(f), /moved to another thread/);
  assert.deepEqual(f.marked, []);
  assert.deepEqual(f.agents[0].metadata, metadata);
  assert.equal(f.imports.length, 1);
});

test("an import that revives background work is undone", async () => {
  const f = await revivedLate(agent("job", root, { archivedAt: ARCHIVED, labels: { "order-up.run": "1" } }));
  await assert.rejects(open(f), /background Order Up worker/);
  assert.ok(f.agents.find((row) => row.id === "job").archivedAt);
});

test("an import that cannot be confirmed opens nothing and a retry finds it", async () => {
  const f = daemon();
  const ref = f.paseo.agents.ref;
  f.paseo.agents.ref = (id) => ({ ...ref(id), refresh: async () => null });
  await assert.rejects(open(f), /Could not confirm the imported session\. Retry/);
  assert.deepEqual(f.marked, []);
  assert.deepEqual(await open(f), { agentId: "new-1", imported: false });
});

test("another record of a worker's handle that moved blocks its revival", async () => {
  const worker = (id, thread) => ({ ...agent(id, root, { archivedAt: ARCHIVED, metadata: { [THREAD_KEY]: thread } }),
    provider: "worker-a", persistence: { provider: "worker-a", sessionId: root } });
  const f = daemon([worker("mine", link()), worker("stray", link(moved))]);
  const threads = createThreads({ owner, exec: f.exec, home: "/home/paseo", records: fakeRecords(() => f.agents),
    providers: async () => ({ "worker-a": { extends: "acp", command: ["buzz", "acp-bridge", "--agent", hex(9), "--owner", owner] } }) });
  await assert.rejects(threads.open({ channel, root, worker: true }, f.paseo), /moved to another thread/);
  assert.deepEqual(f.imports, []);
});
