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
      if (state.result) return state.result;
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
    token: () => handlers.get("setup.work-accounts.set-token")({ targetRevision, revision: "4", account: id, token: null }),
    credentials: () => handlers.get("setup.credentials.set")({ targetRevision, github_read_token: "synthetic-token" }),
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

function failure(work_account, message = "synthetic-token work_account_busy") {
  return JSON.stringify({ error: "error", message, retryable: false, work_account });
}

test("hosted account guidance uses the final refusal and action, never progress or misleading detail", async t => {
  const { token, calls, state } = await setup(t);
  for (const [code, expected] of [
    ["work_accounts_conflict", "Work accounts changed. Refresh them before trying again."],
    ["invalid_work_accounts", "This Sandbox manager cannot use accounts in Paseo yet, or it did not accept this token."],
    ["work_account_delivery_failed", "Saved, but your hosted Paseo daemon was not updated. Retry to update it."],
  ]) {
    const record = failure({ outcome: "refused", code });
    state.result = { code: 4, stderr: `Open the device page and enter ABCD-EFGH. signer_mismatch\n${record}\n` };
    await assert.rejects(token(), { message: expected });
  }
  assert.deepEqual(calls.map(call => call.action), ["set-token", "set-token", "set-token"]);
});

test("uncertain, unknown or malformed replies require readback and never replay the write", async t => {
  const { token, calls, state } = await setup(t);
  const conflict = "work_accounts_conflict";
  const results = [
    failure({ outcome: "indeterminate" }),
    failure({ outcome: "indeterminate", code: conflict }),
    failure({ outcome: "refused", code: "future_code" }),
    failure({ outcome: "uncoded" }),
    failure({ outcome: "invalid_reply" }),
    "Error: " + failure({ outcome: "refused", code: conflict }),
    JSON.stringify({ error: "error", message: conflict, retryable: true, work_account: { outcome: "refused", code: conflict } }),
    failure(null),
    failure({ outcome: "refused", code: [conflict] }),
    failure({ outcome: "refused", code: conflict }).slice(0, -1),
    "work_account_busy\n{",
  ].map(stderr => ({ code: 4, stderr }));
  results.push({ code: null, stderr: conflict }, { code: 0, stderr: conflict, stdout: "{}" });
  for (const result of results) {
    state.result = result;
    await assert.rejects(token(), { message: "Work accounts were not confirmed. Refresh them before retrying. This requires the direct owner identity and a matching manager release." });
  }
  assert.deepEqual(calls.map(call => call.action), results.map(() => "set-token"));
});

test("credential refusals expose only fixed guidance for the matching operation", async t => {
  const { credentials, token, calls, state } = await setup(t);
  for (const [code, expected] of [
    ["invalid_daemon_via_pair", "Enter both valid Via TOML configuration and the dedicated vault token, or clear both together."],
    ["github_login_mismatch", "GitHub rejected this read token or it belongs to a different GitHub account than your enrolled login."],
    ["invalid_git_read_token", "The daemon GitHub read token must be a fine-grained token starting with github_pat_."],
    ["daemon_not_enrolled", "No hosted Paseo daemon is enrolled yet. Run setup on your personal host first."],
  ]) {
    state.result = { code: 4, stderr: failure({ outcome: "refused", code }) };
    await assert.rejects(credentials(), { message: expected });
  }
  await assert.rejects(token(), /Work accounts were not confirmed/);
  assert.deepEqual(calls.map(call => call.action), [...Array(4).fill("set-credentials"), "set-token"]);
});

test("legacy text and JSON still work, while success is read only from stdout", async t => {
  const { token, read, calls, state, accounts } = await setup(t);
  const message = "the Sandbox manager refused the request (invalid_work_accounts): invalid";
  for (const stderr of [message, failure(undefined, message)]) {
    state.result = { code: 4, stderr };
    await assert.rejects(token(), /cannot use accounts in Paseo yet/);
  }
  state.result = { code: 0, stdout: JSON.stringify(accounts), stderr: failure({ outcome: "refused", code: "signer_mismatch" }) };
  assert.equal((await read()).revision, accounts.revision);
  assert.deepEqual(calls.map(call => call.action), ["set-token", "set-token", "list"]);
});
