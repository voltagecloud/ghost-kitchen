import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

const prefix = process.env.PASEO_TEST_PREFIX;
const load = createRequire(join(prefix, "package.json"));
const root = await mkdtemp(join(tmpdir(), "buzz-account-queue-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "setup.cjs");
// Invoke the installed handlers with a controllable manager lookup and CLI.
await load("esbuild").build({
  entryPoints: [fileURLToPath(new URL("./server/setup.ts", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "cjs",
  nodePaths: [join(prefix, "node_modules")],
  plugins: [{ name: "host", setup(builder) {
    builder.onResolve({ filter: /^\.\/buzz$/ }, () => ({ path: "buzz", namespace: "host" }));
    builder.onLoad({ filter: /.*/, namespace: "host" }, () => ({ contents: `
      export const configured = () => false, cleanupWarningPending = () => false;
      export const hostedOwner = () => "a".repeat(64);
      export const hostedManager = signal => globalThis.fixture.manager(signal);
      export const runHostedBuzz = (...args) => globalThis.fixture.cli(...args);
      export const runBuzz = () => { throw Error("unexpected personal CLI"); };
      export const derivePublicKey = runBuzz;` }));
  } }],
});
const contribute = load(output).default;
const flush = () => new Promise(resolve => setImmediate(resolve));

async function setup(t) {
  t.mock.timers.enable({ apis: ["Date", "setTimeout"] });
  t.mock.method(performance, "now", () => Date.now());
  const id = "wa_" + "b".repeat(26), agent = "a".repeat(64);
  const calls = [], handlers = new Map();
  const accounts = { enabled: true, revision: "4", accounts: [{ id, provider: "claude", alias: "A", org: null, status: "ready" }] };
  const routes = [{ provider: "claude", account: id }];
  const state = globalThis.fixture = {
    settings: { status: "ready", values: { enabled: false } },
    manager: async () => "c".repeat(64),
    cli: async (args, input, timeout, signal) => {
      const action = args.at(-1);
      calls.push({ action, timeout, signal });
      await state.before?.(action);
      const reply = action === "list" ? accounts : { agent, revision: "2", routes, pins: [], pins_truncated: false };
      return { code: 0, stdout: JSON.stringify(reply) };
    },
  };
  const dispose = contribute({
    registerSettings: () => ({ subscribe: () => () => {}, read: async () => state.settings }),
    handle: (contract, fn) => handlers.set(contract.name, fn),
  });
  t.after(() => { dispose(); delete globalThis.fixture; });
  const status = () => handlers.get("setup.status")({});
  const { targetRevision } = await status();
  return { calls, state, status, accounts,
    save: () => handlers.get("setup.work-accounts.assign")({ targetRevision, agent, revision: "1", routes }),
    read: () => handlers.get("setup.work-accounts.list")({ targetRevision }) };
}

test("queued save expires inside the RPC budget and cannot write when the list eventually returns", async t => {
  const { read, save, calls, state } = await setup(t);
  const gates = Array.from({ length: 3 }, () => Promise.withResolvers());
  state.before = () => gates[calls.length - 1]?.promise;
  const first = read(), second = read();
  const result = assert.rejects(save(), /timed out/);
  await flush();
  for (const [i, read] of [first, second].entries()) {
    t.mock.timers.tick(20_000);
    gates[i].resolve();
    await read;
    await flush();
  }
  assert.ok(calls[2].timeout <= 20_000);
  t.mock.timers.tick(20_000);
  await result;
  assert.equal(calls[2].signal.aborted, true);
  gates[2].resolve();
  await flush();
  assert.deepEqual(calls.map(c => c.action), ["list", "list", "list"]);
});

test("a late assignment gets only the remaining time and is never retried", async t => {
  const { save, calls, state } = await setup(t);
  const pending = Promise.withResolvers();
  state.manager = async () => { t.mock.timers.tick(9_000); return "c".repeat(64); };
  state.before = action => action === "list" ? t.mock.timers.tick(29_000) : pending.promise;
  const result = assert.rejects(save(), /timed out.*[Rr]efresh/);
  await flush();
  assert.equal(calls[1].action, "assign");
  assert.ok(calls[1].timeout > 0 && calls[1].timeout <= 22_000);
  t.mock.timers.tick(22_000);
  await result;
  assert.equal(calls[1].signal.aborted, true);
  pending.resolve();
  await flush();
  assert.deepEqual(calls.map(c => c.action), ["list", "assign"]);
});

test("readiness and assignment share one queue turn", async t => {
  const { read, save, calls, state } = await setup(t);
  const pending = Promise.withResolvers();
  state.before = () => pending.promise;
  const saving = save();
  await flush();
  const reading = read();
  pending.resolve();
  await Promise.all([saving, reading]);
  assert.deepEqual(calls.map(c => c.action), ["list", "assign", "list"]);
});

test("a connection change during discovery or validation prevents the write", async t => {
  for (const phase of ["discovery", "list"]) {
    const { save, state, calls, status } = await setup(t);
    const rotate = async () => {
      state.settings = { status: "ready", values: { enabled: true, manager: "d".repeat(64) } };
      await status();
    };
    if (phase === "discovery") state.manager = async () => { await rotate(); return "c".repeat(64); };
    else state.before = rotate;
    await assert.rejects(save(), /connection changed/);
    assert.equal(calls.length, phase === "discovery" ? 0 : 1);
    t.mock.timers.reset();
  }
});

test("an expired queued save cannot start after an earlier command drains", async t => {
  const { read, save, state, calls } = await setup(t);
  const blocked = Promise.withResolvers();
  state.before = () => blocked.promise;
  const first = assert.rejects(read(), /timed out/);
  await flush();
  const queued = assert.rejects(save(), /timed out/);
  t.mock.timers.tick(60_000);
  await Promise.all([first, queued]);
  blocked.resolve();
  await flush();
  assert.deepEqual(calls.map(c => c.action), ["list"]);
  await read();
  assert.deepEqual(calls.map(c => c.action), ["list", "list"]);
});

test("the manager's fresh list must still authorize every saved route", async t => {
  const { accounts, save, calls } = await setup(t);
  const [row] = accounts.accounts;
  for (const change of [{ status: "on_hold" }, { status: "pending" }, { status: "revoked" },
    { cleanup_pending: true }, { provider: "codex" }, null]) {
    accounts.accounts = change ? [{ ...row, ...change }] : [];
    await assert.rejects(save(), /Refresh accounts/);
  }
  accounts.accounts = [row];
  accounts.enabled = false;
  await assert.rejects(save(), /Refresh accounts/);
  assert.ok(calls.every(c => c.action === "list"));
});
