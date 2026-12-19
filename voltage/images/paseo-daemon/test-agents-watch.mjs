import assert from "node:assert/strict";
import { THREADS_ID, buzzProviders, isThreadsProvider, pluginProviders, withAgents } from "./providers.mjs";
import { reconcileNativeProfiles } from "./native-profiles.mjs";
import { watchInputs } from "./input-watch.mjs";
import { mkdtemp, rename, rm, symlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { buzz, checkOnce, createAboutRefresher, fetchAbouts, watchOnce } from "./agents-watch.mjs";
import { createRestorer, restorable } from "./restore.mjs";

const owner = "b".repeat(64);
const agent = (id, label, key) => ({ id, label, agent: key.repeat(64), channel: "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e" });
const brokkr = agent("brokkr", "Brokkr", "a");
const tyr = agent("tyr", "Tyr", "c");

// The builder validates every field and keeps reserved ids out.
for (const [row, agents, message] of [
  ["not an array", {}, "JSON array"],
  ["bad id", [{ ...brokkr, id: "Bad_Id" }], ".id must match"],
  ["reserved", [{ ...brokkr, id: "claude" }], "reserved or duplicated"],
  ["duplicate", [brokkr, brokkr], "reserved or duplicated"],
  ["threads id", [{ ...brokkr, id: THREADS_ID }], "reserved or duplicated"],
  ["work account id", [{ ...brokkr, id: `wa-${"a".repeat(26)}` }], "reserved or duplicated"],
  ["bad key", [{ ...brokkr, agent: "x" }], ".agent must be"],
  ["bad channel", [{ ...brokkr, channel: "x" }], ".channel must be a UUID"],
]) {
  assert.throws(() => buzzProviders(agents, owner, ["claude"]), (error) => error.message.includes(message), row);
}
assert.throws(() => buzzProviders([brokkr], "", []), /OWNER is required/);
// Only the exact account pattern is reserved; manager ids such as a slug
// with a key suffix may still start with "wa-".
assert.ok(buzzProviders([{ ...brokkr, id: "wa-bot-deadbeef" }], owner, [])["wa-bot-deadbeef"]);
assert.throws(() => reconcileNativeProfiles({ daemon: {} }, [{ ...brokkr, id: `wa-${"a".repeat(26)}` }], owner), /reserved or duplicated/);
const built = buzzProviders([brokkr], owner, ["claude"]);
assert.equal(built.brokkr.env.GH_TOKEN, "", "the Buzz bridge must not inherit the discovery credential");
assert.deepEqual(built.brokkr.command, ["buzz", "acp-bridge", "--agent", brokkr.agent, "--channel", brokkr.channel, "--owner", owner]);
assert.deepEqual(built.brokkr.models, [{ id: "buzz", label: "Brokkr", isDefault: true }]);

// With an owner, one more provider joins channel threads. It drives no agent,
// gets the same credential-free environment, and is never restored unasked:
// it lists every thread of every workspace channel, not the developer's own.
// The image's Paseo 0.19 cannot run plugin providers, so by default
// config.json holds the whole bridge entry.
const full = built[THREADS_ID];
assert.equal(full.extends, "acp");
assert.deepEqual(full.command, ["buzz", "acp-bridge", "--threads", "--owner", owner]);
assert.deepEqual(full.env, built.brokkr.env);
assert.deepEqual(full.paseoTools, { enabled: false });
assert.deepEqual([isThreadsProvider(full), isThreadsProvider(built.brokkr)], [true, false]);
// On a daemon that runs plugin providers, the Buzz threads plugin registers it
// (so its transformer can show the thread view), and config.json holds only an
// override without `extends` or a command: an `extends` entry would shadow the
// plugin's provider.
const threads = buzzProviders([brokkr], owner, ["claude", "codex"], true)[THREADS_ID];
assert.equal(threads.extends, undefined);
assert.equal(threads.command, undefined);
assert.equal(threads.label, "Buzz threads");
assert.deepEqual(threads.env, built.brokkr.env);
assert.deepEqual(threads.paseoTools, { enabled: false });
assert.equal(isThreadsProvider(threads), true);
// An override written before the label rename is still the threads provider.
assert.equal(isThreadsProvider({ ...threads, label: "Buzz channels" }), true);
assert.equal(isThreadsProvider({ ...threads, label: "Codex" }), false);
assert.equal(pluginProviders({ BUZZ_PASEO_PLUGIN_PROVIDERS: "1" }), true);
assert.equal(pluginProviders({}), false);
assert.deepEqual(Object.keys(buzzProviders([], owner, [])), [THREADS_ID], "threads need no remote agent");
assert.deepEqual(buzzProviders([], "", []), {}, "without an owner there are no channels to join");
assert.deepEqual(restorable([{ id: "brokkr", threads: false }, { id: THREADS_ID, threads: true }]).map(({ id }) => id), ["brokkr"]);
// Replacing the list keeps every other provider and replaces only Buzz ones.
const config = { daemon: { x: 1 }, agents: { providers: { claude: { enabled: true, label: "PA" }, codex: { enabled: false }, ...built } } };
const swapped = withAgents(config, [tyr], owner);
assert.deepEqual(Object.keys(swapped.agents.providers).sort(), [THREADS_ID, "claude", "codex", "tyr"]);
assert.equal(swapped.agents.providers.claude.label, "PA");
assert.deepEqual(swapped.daemon, { x: 1 });
// The threads entry always follows the daemon: an `extends` entry becomes the
// override where the plugin owns the provider, and back where it cannot.
const legacy = { agents: { providers: { [THREADS_ID]: { extends: "acp", label: "Buzz channels", command: ["buzz", "acp-bridge", "--threads", "--owner", owner] } } } };
assert.deepEqual(withAgents(legacy, [], owner, true).agents.providers[THREADS_ID], threads);
const overridden = { agents: { providers: { [THREADS_ID]: threads } } };
assert.deepEqual(withAgents(overridden, [], owner, false).agents.providers[THREADS_ID], full);

// The watcher requests queued reconciliation on every poll;
// an invalid list or failed reload keeps the state for a retry.
let written = null;
let reloads = 0;
let reloadOk = true;
const logs = [];
const deps = (text) => {
  let applied = structuredClone(config);
  return ({
  readAgents: async () => text,
  readConfig: async () => applied,
  writeConfig: async (next) => { written = next; },
  reload: async () => {
    reloads += 1;
    if (reloadOk && text !== null) applied = withAgents(applied, JSON.parse(text), owner);
    return reloadOk;
  },
  owner,
  log: (line) => logs.push(line),
});
};
let state = { applied: JSON.stringify([brokkr]) };
let result = await checkOnce({ state, ...deps(null) });
assert.equal(result.outcome, "reloaded");
result = await checkOnce({ state, ...deps(JSON.stringify([brokkr], null, 2)) });
assert.equal(result.outcome, "reloaded", "unchanged roster still reconciles managed profile drift");
assert.equal(reloads, 2);
result = await checkOnce({ state, ...deps(JSON.stringify([brokkr, tyr])) });
assert.equal(result.outcome, "reloaded");
assert.deepEqual(result.added, ["tyr"], "only the new provider's conversations are restored");
assert.equal(reloads, 3);
state = result.state;
written = null;
result = await checkOnce({ state, ...deps(JSON.stringify([{ ...tyr, id: "claude" }])) });
assert.equal(result.outcome, "invalid");
assert.equal(written, null, "an invalid list never rewrites the config");
result = await checkOnce({ state, ...deps("{not json") });
assert.equal(result.outcome, "invalid");
const moved = { ...brokkr, channel: "0f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e" };
result = await checkOnce({ state, ...deps(JSON.stringify([moved, tyr])) });
assert.equal(result.outcome, "reloaded");
assert.deepEqual(result.added, [], "a changed provider is not restored: Paseo already has its conversations");
reloadOk = false;
result = await checkOnce({ state, ...deps(JSON.stringify([tyr])) });
assert.equal(result.outcome, "reload_failed");
assert.equal(result.state.reloadPending, true, "a failed reload is retried even if disk already matches");
assert.ok(!logs.join(" ").includes(owner));

// The loop iteration hands only added providers to the restorer, and starts
// its attempts even when the check fails.
reloadOk = true;
const passes = [];
const restorer = createRestorer({ pass: async (tasks) => { passes.push(tasks); return new Map(); } });
// Lets a started pass finish without starting one.
const settle = () => new Promise((resolve) => setImmediate(resolve));
result = await watchOnce({ state: { applied: JSON.stringify([brokkr]) }, ...deps(JSON.stringify([brokkr, tyr])), restorer });
assert.equal(result.outcome, "reloaded");
await settle();
assert.deepEqual(passes, [[{ id: "tyr", sessions: null }]], "the added provider is restored");
await watchOnce({ state: result.state, ...deps(JSON.stringify([moved, tyr])), restorer });
await settle();
assert.equal(passes.length, 1, "a changed provider is not restored");
restorer.add(["brokkr"]);
await assert.rejects(watchOnce({ state, ...deps(null), readAgents: async () => { throw new Error("read failed"); }, restorer }));
await settle();
assert.deepEqual(passes[1], [{ id: "brokkr", sessions: null }], "a failed check still starts due restores");
// Channel-less entries work at startup and on reload, with no --channel argv.
const channelLess = { ...tyr };
delete channelLess.channel;
assert.deepEqual(buzzProviders([channelLess], owner, []).tyr.command,
  ["buzz", "acp-bridge", "--agent", tyr.agent, "--owner", owner]);
assert.throws(() => buzzProviders([{ ...tyr, channel: null }], owner, []), /channel must be a UUID/);
assert.equal(written, null, "watcher never writes config outside the daemon mutation queue");
// The input may change after the watcher reads it but before queued reload.
let actual = withAgents(config, [brokkr], owner);
const raced = await checkOnce({ state: { applied: JSON.stringify([brokkr]) },
  ...deps(JSON.stringify([brokkr, tyr])), readConfig: async () => actual,
  reload: async () => true });
assert.deepEqual(raced.added, [], "do not mark an unapplied provider restored");
actual = withAgents(config, [brokkr, tyr], owner);
const reenrolled = await checkOnce({ ...deps(JSON.stringify([brokkr, tyr])),
  state: raced.state, readConfig: async () => actual, reload: async () => true });
assert.deepEqual(reenrolled.added, ["tyr"], "re-enrollment still restores the provider");
let reads = 0;
await assert.rejects(checkOnce({ ...deps(JSON.stringify([brokkr, tyr])), state: raced.state,
  readConfig: async () => { if (++reads > 1) throw new Error("post-reload read failed"); return actual; } }));
// Idle steady state must not spawn a process on this one-CPU daemon.
const stable = reconcileNativeProfiles(withAgents(config, [brokkr], owner), [brokkr], owner);
let idleReloads = 0;
let idleState = { applied: JSON.stringify([brokkr]) };
for (let count = 0; count < 4; count++) {
  const idle = await checkOnce({ ...deps(JSON.stringify([brokkr])), state: idleState,
    readConfig: async () => stable, reload: async () => { idleReloads++; return true; } });
  assert.equal(idle.outcome, "unchanged");
  idleState = idle.state;
}
assert.equal(idleReloads, 0);
const pending = await checkOnce({ ...deps(JSON.stringify([brokkr])), state: { ...idleState, reloadPending: true },
  readConfig: async () => stable, reload: async () => { idleReloads++; return true; } });
assert.equal(pending.outcome, "reloaded");
assert.equal(idleReloads, 1);
const edited = structuredClone(stable);
edited.daemon.agentProfiles[0].model = "wrong";
const repaired = await checkOnce({ ...deps(JSON.stringify([brokkr])), state: idleState,
  readConfig: async () => edited, reload: async () => { idleReloads++; return true; } });
assert.equal(repaired.outcome, "reloaded", "managed drift still triggers queued reconciliation");
const invalidNull = await checkOnce({ ...deps("null"), state: idleState,
  readConfig: async () => stable, reload: async () => { throw new Error("must not reload null roster"); } });
assert.equal(invalidNull.outcome, "invalid", "present JSON null is not a missing mount");
// Each owned agent's about comes from one batched profile read. Only a
// profile authored by a requested agent counts; anything else stays unknown.
const calls = [];
const profilesRun = (profiles) => async (args) => { calls.push(args); return JSON.stringify(profiles); };
const other = "d".repeat(64);
let found = await fetchAbouts([brokkr.agent, tyr.agent], profilesRun([
  { pubkey: brokkr.agent, about: "Builds.\nShips\u202e." },
  { pubkey: other, about: "Not an owned agent" },
  { pubkey: tyr.agent, name: "Tyr" },
]));
assert.deepEqual(calls[0], ["--format", "json", "users", "get", "--pubkey", brokkr.agent, "--pubkey", tyr.agent]);
assert.deepEqual(found, new Map([[brokkr.agent, "Builds. Ships."], [tyr.agent, ""]]), "a profile without about clears; others are ignored");
found = await fetchAbouts([brokkr.agent, tyr.agent], profilesRun([{ pubkey: brokkr.agent, about: "One" }, { pubkey: brokkr.agent, about: "Two" }]));
assert.deepEqual(found, new Map(), "a repeated or missing profile stays unknown");
await assert.rejects(fetchAbouts([tyr.agent], async () => "secret-looking output"), (error) => error.message === "unparseable users get output");
await assert.rejects(fetchAbouts([tyr.agent], async () => "{}"), /unexpected users get output/);

// The refresher runs one lookup at a time, never awaited by the check loop.
let clock = 0, cache = new Map(), writes = [];
const refreshLogs = [];
let lookup = async () => new Map();
const refresher = createAboutRefresher({
  fetch: (pubkeys) => lookup(pubkeys), now: () => clock, refreshMs: 300_000, retryMs: 30_000,
  readCache: async () => cache,
  writeCache: async (next) => { writes.push(next); cache = new Map(Object.entries(next.abouts)); },
  log: (line) => refreshLogs.push(line),
});
let release;
lookup = () => new Promise((resolve) => { release = resolve; });
const firstRefresh = refresher.tick([brokkr.agent, tyr.agent]);
assert.ok(firstRefresh, "a new roster agent is looked up at once");
assert.equal(refresher.tick([brokkr.agent, tyr.agent]), null, "only one lookup runs at a time");
await new Promise(setImmediate);
release(new Map([[brokkr.agent, "Builds."], [tyr.agent, "Reviews."]]));
await firstRefresh;
assert.deepEqual(writes.at(-1), { version: 1, abouts: { [brokkr.agent]: "Builds.", [tyr.agent]: "Reviews." } });
assert.equal(refresher.tick([brokkr.agent, tyr.agent]), null, "no lookup before the refresh interval");
// A failed lookup changes nothing and backs off, capped at the interval.
lookup = async () => { throw new Error("relay unavailable"); };
clock = 300_000;
const writesBeforeFailure = writes.length;
for (const delay of [30_000, 60_000, 120_000, 240_000, 300_000, 300_000]) {
  await refresher.tick([brokkr.agent, tyr.agent]);
  assert.equal(refresher.tick([brokkr.agent, tyr.agent]), null);
  clock += delay - 1;
  assert.equal(refresher.tick([brokkr.agent, tyr.agent]), null, `retry waits ${delay} ms`);
  clock += 1;
}
assert.equal(writes.length, writesBeforeFailure, "a failed lookup never rewrites the cache");
assert.match(refreshLogs[0], /keeping profile notes/);
// Success removes unknown cache entries; existing profile notes live in the ledger.
lookup = async () => new Map([[brokkr.agent, "Builds more."]]);
await refresher.tick([brokkr.agent, tyr.agent]);
assert.deepEqual(writes.at(-1).abouts, { [brokkr.agent]: "Builds more." });
const third = "e".repeat(64);
lookup = async (pubkeys) => { calls.push(pubkeys); return new Map(); };
await refresher.tick([tyr.agent, third]);
assert.deepEqual(calls.at(-1), [tyr.agent, third], "an added agent is looked up before the interval");
assert.deepEqual(writes.at(-1).abouts, {});
await refresher.tick([]);

// Empty rosters invalidate cached defaults and fence an earlier lookup.
lookup = async () => new Map([[brokkr.agent, "Old default."]]);
await refresher.tick([brokkr.agent]);
assert.equal(cache.get(brokkr.agent), "Old default.");
clock += 300_000;
lookup = () => new Promise((resolve) => { release = resolve; });
const staleRefresh = refresher.tick([brokkr.agent]);
await new Promise(setImmediate);
await refresher.tick([]);
assert.equal(cache.size, 0, "removing the final agent clears its cached default");
release(new Map([[brokkr.agent, "Late stale default."]]));
await staleRefresh;
assert.equal(cache.size, 0, "an in-flight lookup cannot repopulate removed agents");
lookup = async () => new Map();
await refresher.tick([brokkr.agent]);
assert.equal(cache.size, 0, "re-enrollment with no profile event has no stale default");
const reEnrolled = reconcileNativeProfiles(withAgents(config, [brokkr], owner), [brokkr], owner, cache);
assert.equal(reEnrolled.daemon.agentProfiles.find((profile) => profile.provider === brokkr.id).notes, undefined);
// Removal/re-enrollment before invalidation finishes must still clear old data.
clock += 300_000;
lookup = async () => new Map([[brokkr.agent, "Another old default."]]);
await refresher.tick([brokkr.agent]);
lookup = async () => new Map();
const removeThen = refresher.tick([]);
const immediateReturn = refresher.tick([brokkr.agent]);
await Promise.all([removeThen, immediateReturn]);
assert.equal(cache.size, 0, "a superseded removal still invalidates the old cache entry");

// A loop iteration starts the lookup without waiting for it.
const ticked = [];
const pendingLookup = { tick: (keys) => { ticked.push(keys); return new Promise(() => {}); } };
const iteration = await watchOnce({ state: { applied: JSON.stringify([brokkr]) }, ...deps(JSON.stringify([brokkr, tyr])),
  restorer: createRestorer({ pass: async () => new Map() }), abouts: pendingLookup });
assert.equal(iteration.outcome, "reloaded");
assert.deepEqual(ticked, [[brokkr.agent, tyr.agent].sort()], "the lookup covers the applied owned roster");
await watchOnce({ state: iteration.state, ...deps(null), readAgents: async () => { throw new Error("read failed"); },
  restorer: createRestorer({ pass: async () => new Map() }), abouts: pendingLookup }).catch(() => {});
assert.equal(ticked.length, 2, "a failed check still starts a due lookup");

// The check reads the cached abouts like the reload hook, so a changed about is drift.
const notedConfig = reconcileNativeProfiles(withAgents(config, [brokkr], owner), [brokkr], owner, new Map([[brokkr.agent, "Builds."]]));
const aboutCheck = (about) => checkOnce({ ...deps(JSON.stringify([brokkr])), state: idleState,
  readConfig: async () => notedConfig, readAbouts: async () => about, reload: async () => { idleReloads++; return true; } });
const reloadsBefore = idleReloads;
assert.equal((await aboutCheck(new Map([[brokkr.agent, "Builds."]]))).outcome, "unchanged");
assert.equal((await aboutCheck(new Map())).outcome, "unchanged", "an unknown about is not drift");
assert.equal((await aboutCheck(new Map([[brokkr.agent, "Builds more."]]))).outcome, "unchanged", "later about changes do not overwrite the seed");
assert.equal(idleReloads, reloadsBefore);
// The production runner bounds the lookup process: deadline, output size and
// exit status. A stub `buzz` on PATH stands in for the CLI.
const stubDir = await mkdtemp(path.join(os.tmpdir(), "agents-watch-buzz-"));
const savedPath = process.env.PATH;
try {
  await writeFile(path.join(stubDir, "buzz"), `#!/bin/sh
case "$*" in
  *ok*) printf '[{"pubkey":"%s","about":"Stub"}]' "$4" ;;
  *slow*) sleep 30 ;;
  *large*) head -c 4096 /dev/zero ;;
  *) exit 3 ;;
esac
`, { mode: 0o755 });
  process.env.PATH = `${stubDir}:${savedPath}`;
  assert.equal(await buzz(["users", "get", "ok", tyr.agent]), `[{"pubkey":"${tyr.agent}","about":"Stub"}]`);
  await assert.rejects(buzz(["users", "get", "fail"]), /failed or timed out/);
  const started = Date.now();
  await assert.rejects(buzz(["users", "get", "slow"], { timeoutMs: 200 }), /failed or timed out/);
  assert.ok(Date.now() - started < 10_000, "the deadline kills the lookup");
  await assert.rejects(buzz(["users", "get", "large"], { maxBytes: 1024 }), /output too large/);
} finally {
  process.env.PATH = savedPath;
  await rm(stubDir, { recursive: true, force: true });
}
console.log("agents-watch: ok");

// A fresh watcher must prune an already-empty roster's retained cache too.
let retained = new Map([[brokkr.agent, "Removed while stopped"]]);
const emptyStartup = createAboutRefresher({ fetch: async () => { throw new Error("unexpected lookup"); },
  readCache: async () => retained, writeCache: async (value) => { retained = new Map(Object.entries(value.abouts)); }, log: () => {} });
await emptyStartup.tick([]);
assert.equal(retained.size, 0);

// Work accounts: an id, provider or alias change requests a reload; a
// token-only change does not, because provider entries hold no token (the
// launcher stops a session whose token changes). An invalid file keeps the
// current providers. User providers are never touched.
{
  const { assistantPolicy, withWorkAccounts } = await import("./assistant-providers.mjs");
  const policy = assistantPolicy({});
  const first = { id: `wa_${"a".repeat(26)}`, provider: "claude", alias: "Acme", token: "sk-ant-oat01-first-token" };
  const firstId = `wa-${"a".repeat(26)}`;
  const mine = { extends: "codex", label: "Mine" };
  let loaded = { accounts: [first] };
  let applied = { agents: { providers: { claude: { enabled: false }, mine } } };
  let accountReloads = 0;
  const check = (state) => checkOnce({
    state, owner: "", log: () => {}, policy, readAgents: async () => null, readConfig: async () => applied,
    readWorkAccounts: async () => loaded,
    // The daemon's reload hook rebuilds from the same file.
    reload: async () => { accountReloads += 1; if (loaded.accounts) applied = withWorkAccounts(applied, loaded.accounts, policy); return true; },
  });
  let checked = await check({ applied: "[]" });
  assert.equal(checked.outcome, "reloaded", "a new account requests a reload");
  assert.equal(applied.agents.providers[firstId].label, "Personal assistant (Claude · Acme)");
  checked = await check(checked.state);
  assert.equal(checked.outcome, "unchanged");
  loaded = { accounts: [{ ...first, token: "sk-ant-oat01-rotated-token" }] };
  checked = await check(checked.state);
  assert.equal(checked.outcome, "unchanged", "a token-only change is not provider drift");
  assert.equal(accountReloads, 1);
  loaded = { accounts: [{ ...first, alias: "Renamed" }] };
  checked = await check(checked.state);
  assert.equal(checked.outcome, "reloaded", "an alias change requests a reload");
  assert.equal(applied.agents.providers[firstId].label, "Personal assistant (Claude · Renamed)");
  const second = { id: `wa_${"b".repeat(26)}`, provider: "codex", alias: "GPT", token: "at-second-token" };
  loaded = { accounts: [second] };
  checked = await check(checked.state);
  assert.equal(checked.outcome, "reloaded", "an id change requests a reload");
  assert.deepEqual(Object.keys(applied.agents.providers), ["claude", "mine", `wa-${"b".repeat(26)}`]);
  loaded = { error: "the work accounts file has an unsupported version" };
  checked = await check(checked.state);
  assert.equal(checked.outcome, "unchanged", "an invalid file keeps the current providers");
  loaded = { accounts: [] };
  checked = await check(checked.state);
  assert.equal(checked.outcome, "reloaded");
  assert.deepEqual(applied.agents.providers, { claude: { enabled: false }, mine });
  assert.equal(accountReloads, 4);
  console.log("agents-watch work accounts: ok");
}

// A Kubernetes Secret update swaps ..data, leaving the public name unchanged.
// Hold the first check open to exercise an update racing with reconciliation.
{
  const dir = await mkdtemp(path.join(os.tmpdir(), "projection-"));
  const file = path.join(dir, "agents.json");
  await symlink("..data/agents.json", file);
  await symlink("old", path.join(dir, "..data"));
  let checks = 0, release, observed, deadline;
  const first = new Promise((resolve) => { release = resolve; });
  const second = new Promise((resolve) => { observed = resolve; });
  const close = watchInputs([file], async () => {
    if (++checks === 1) await first;
    else observed();
  }, 60_000);
  try {
    await symlink("new", path.join(dir, "next"));
    await rename(path.join(dir, "next"), path.join(dir, "..data"));
    assert.equal(checks, 1);
    release();
    await Promise.race([second, new Promise((_, reject) => {
      deadline = setTimeout(() => reject(new Error("missed Secret rotation")), 3000);
    })]);
  } finally {
    clearTimeout(deadline);
    close();
    await rm(dir, { recursive: true, force: true });
  }
}
