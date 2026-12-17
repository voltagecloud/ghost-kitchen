// Exercise the stock daemon, its persisted timeline and the real plugin.
// Only the Buzz CLI and bridge are synthetic.
import assert from "node:assert/strict";
import { spawn, execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { promisify } from "node:util";
import { once } from "node:events";
import { link, mkdir, mkdtemp, readdir, readFile, rm, rmdir, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { createInboxPush } from "./channels/server/inbox.mjs";
import { run as execute } from "./channels/server/activity.mjs";
import { routeOf } from "./channels/shared/thread-view.mjs";

const prefix = process.env.PASEO_TEST_PREFIX;
if (!prefix) throw new Error("set PASEO_TEST_PREFIX to the stock 0.19.1 install");
const { createHostClient } = await import(pathToFileURL(path.join(prefix, "node_modules/@getpaseo/client/dist/node/index.js")));
const dir = await mkdtemp(path.join(tmpdir(), "g1-"));
const work = path.join(dir, "work");
const port = String(7000 + Math.floor(Math.random() * 1000));
const harness = path.join(import.meta.dirname, "prototype/harness");
const json = async (file) => JSON.parse(await readFile(file, "utf8"));

let stopped = true;
async function run(flags, check) {
  stopped = false;
  const proc = spawn(process.execPath, [path.join(harness, "start.mjs"), "--stock-manifest", ...flags], {
    env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_WORK: work, HARNESS_PORT: port, HARNESS_LIVE_REPLY: "1" },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const exited = once(proc, "exit");
  const client = createHostClient("127.0.0.1:" + port, { clientId: "test-threads", clientType: "cli" });
  const failures = [];
  const timer = setTimeout(() => {
    failures.push(new Error("Paseo harness deadline exceeded"));
    proc.kill();
  }, 90000);
  try {
    let output = "";
    for await (const chunk of proc.stdout) {
      output += chunk;
      if (output.includes("Ctrl-C")) break;
    }
    assert.ok(output.includes("Ctrl-C"), "daemon did not start");
    await client.connect();
    const state = await json(path.join(work, "state.json"));
    const timeline = async () => {
      const result = await client.fetchAgentTimeline(state.agentId);
      assert.equal(result.error, null);
      assert.deepEqual(routeOf(result.agent.metadata), { channel: state.channel, root: state.root });
      return result.entries.map((e) => e.item);
    };
    await check(state, client, timeline);
  } catch (error) {
    failures.push(error);
  } finally {
    try {
      await Promise.race([client.close(), sleep(5000, null, { ref: false }).then(() => {
        throw new Error("Paseo client close timed out");
      })]);
    } catch (error) {
      failures.push(error);
    } finally {
      proc.kill();
      const [code, signal] = await exited;
      clearTimeout(timer);
      stopped = code === 0 && !signal;
      if (!stopped) failures.push(new Error(`Harness shutdown failed (exit ${code}, signal ${signal})`));
    }
  }
  if (failures.length) throw new AggregateError(failures, "Stock thread daemon check failed");
}

async function prompt(state, client, timeline) {
  await client.sendAgentMessage(state.agentId, "Synthetic question");
  for (let i = 0; i < 100; i++) {
    const rows = await timeline();
    if (rows.some((row) => row.data?.body === "Synthetic live reply")) return rows;
    await sleep(100);
  }
  assert.fail("missing live reply");
}

const start = path.join(harness, "start.mjs");
async function failedStartup(cleanupFailure) {
  // The CLI reports a running plugin but there is no client module.
  // Optionally make state.json a directory so teardown also fails.
  const bin = path.join(dir, "node_modules/.bin");
  await mkdir(bin, { recursive: true });
  await writeFile(path.join(bin, "paseo"), `#!/bin/sh
if [ "$1" = daemon ]; then exec sleep 30; fi
${cleanupFailure ? "mkdir state.json" : ""}
echo '[{"id":"buzz-channels","status":"running"}]'
`, { mode: 0o700 });
  const scratch = path.join(dir, "failed");
  await assert.rejects(promisify(execFile)(process.execPath, [start, "--stock-manifest"], {
    env: { PATH: process.env.PATH, PASEO_PREFIX: dir, HARNESS_WORK: scratch },
    timeout: 25000,
  }), (error) => {
    assert.equal(error.code, 1);
    assert.match(error.stderr, /startup failed/);
    assert.equal(error.stderr.includes("shutdown failed"), cleanupFailure);
    return true;
  });
  const marker = path.join(scratch, "daemon-group.json");
  if (cleanupFailure) {
    const { daemonPid } = await json(marker);
    assert.throws(() => process.kill(-daemonPid, 0), { code: "ESRCH" });
    // Only the test owns this unexpected directory.
    await rmdir(path.join(scratch, "state.json"));
  } else {
    await assert.rejects(readFile(marker), { code: "ENOENT" });
  }
}

// Deliver SIGTERM while a specific write is pending, without timing sleeps
// in the parent or test hooks in the production harness.
async function interruptWrite(target, diskFull = false, scratch = path.join(dir, "cancel")) {
  const token = randomUUID();
  const sentinel = path.join(dir, "write.finished");
  // Keep stale evidence from the previous invocation. Only this run's
  // token and detached daemon group can satisfy the assertions.
  await writeFile(sentinel, JSON.stringify({ token: "stale" }));
  const afterSpawn = target.endsWith(".tmp");
  const hook = path.join(dir, "interrupt.mjs");
  await writeFile(hook, `
    import fs from "node:fs/promises";
    import { syncBuiltinESMExports } from "node:module";
    const write = fs.writeFile;
    fs.writeFile = async (file, ...args) => {
      if (file.endsWith(${JSON.stringify(target)})) {
        const daemonPid = ${afterSpawn} ? JSON.parse(args[0]).daemonPid : null;
        process.kill(process.pid, "SIGTERM");
        await new Promise(resolve => setTimeout(resolve, 500));
        if (${diskFull}) await write(file, args[0].slice(0, 2), args[1]);
        else await write(file, ...args);
        await write(${JSON.stringify(sentinel)}, JSON.stringify({ token: ${JSON.stringify(token)}, daemonPid }));
        if (${diskFull}) throw Object.assign(new Error("synthetic ENOSPC"), { code: "ENOSPC" });
        return;
      }
      return write(file, ...args);
    };
    syncBuiltinESMExports();
  `);
  const proc = spawn(process.execPath, ["--import", hook, start, "--restart", "--stock-manifest", "--no-open"], {
    env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_WORK: scratch, HARNESS_PORT: port },
    stdio: ["ignore", "ignore", "pipe"], detached: true, timeout: 45000,
  });
  let diagnostic = "";
  proc.stderr.on("data", chunk => { diagnostic = (diagnostic + chunk).slice(-4096); });
  assert.deepEqual(await once(proc, "close"), [afterSpawn && !diskFull ? 0 : 1, null], diagnostic);
  if (diskFull) assert.match(diagnostic, /ENOSPC/);
  assert.throws(() => process.kill(-proc.pid, 0), { code: "ESRCH" });
  await assert.rejects(readdir(scratch + ".lock"), { code: "ENOENT" });
  const finished = await json(sentinel);
  assert.equal(finished.token, token);
  if (afterSpawn) {
    assert.ok(Number.isSafeInteger(finished.daemonPid) && finished.daemonPid > 1);
    assert.throws(() => process.kill(-finished.daemonPid, 0), { code: "ESRCH" });
  }
  for (const file of ["state.json", "state.json.tmp", "daemon-group.json", "daemon-group.json.tmp"]) {
    await assert.rejects(readFile(path.join(scratch, file)), { code: "ENOENT" });
  }
}

try {
  await interruptWrite(".nsc-harness", true);
  await interruptWrite(".nsc-harness");
  await interruptWrite("fixtures/taylor/activity.json");
  await interruptWrite("daemon-group.json.tmp");
  await interruptWrite("state.json.tmp");
  await interruptWrite("daemon-group.json.tmp");
  await failedStartup(false);
  await failedStartup(true);
  // Hold preflight in the prior-group wait, then cancel before spawn.
  const scratch = path.join(dir, "failed");
  const prior = spawn("sleep", ["30"], { detached: true });
  try {
    await writeFile(path.join(scratch, "daemon-group.json"), JSON.stringify({ daemonPid: prior.pid }));
    const attempt = spawn(process.execPath, [start, "--restart"], {
      env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_WORK: scratch },
      stdio: "ignore",
    });
    const exited = once(attempt, "exit");
    for (let n = 0; n < 100; n++) {
      if (await readdir(scratch + ".lock").catch(() => null)) break;
      await sleep(20);
    }
    await sleep(100);
    attempt.kill();
    assert.deepEqual(await exited, [1, null]);
    await assert.rejects(readdir(scratch + ".lock"), { code: "ENOENT" });
  } finally {
    prior.kill();
    await once(prior, "exit");
  }
  await failedStartup(false);
  let id, history, inboxId;
  const broken = path.join(work, "paseo-home/agents/broken.json");
  const truncated = '{"provider":"buzz-threads",';
  async function inbox(state, client) {
    // The fallback runs in this process, so select the same import encoding
    // as the daemon. The spawned harness uses its own explicit environment.
    process.env.BUZZ_PASEO_PLUGIN_PROVIDERS = "1";
    const home = path.join(work, "home");
    await mkdir(path.join(home, "buzz"), { recursive: true });
    const exec = (command, args, timeout) => execute(path.join(prefix, "node_modules/.bin", command),
      args, timeout, undefined, undefined, { HOME: home, PASEO_HOME: state.home, BUZZ_PASEO_PLUGIN_PROVIDERS: "1" });
    const [mention] = (await json(path.join(work, "fixtures/taylor/inbox.json"))).items;
    await createInboxPush({ home, exec, delays: [] })(mention);
    const listed = await exec("paseo", ["agent", "ls", "--json", "--global", "--label", "buzz.inbox=1"]);
    const sessions = JSON.parse(listed.stdout);
    assert.equal(sessions.length, 1);
    const expected = inboxId ? 2 : 1;
    inboxId ??= sessions[0].id;
    assert.equal(sessions[0].id, inboxId);
    assert.notEqual(inboxId, state.agentId);
    const result = await client.fetchAgentTimeline(inboxId);
    assert.equal(result.error, null);
    assert.equal(result.entries.filter(({ item }) => item.text === "Synthetic inbox notification").length, expected);
    assert.ok(result.entries.every(({ item }) => ["assistant_message", "user_message"].includes(item.type)));
  }
  await run([], async (state, client, timeline) => {
    id = state.agentId;
    const marker = path.join(work, "daemon-group.json");
    const before = await json(marker);
    await assert.rejects(promisify(execFile)(process.execPath, [start, "--plain"], {
      env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_WORK: work },
      timeout: 5000,
    }), /Harness work directory locked/);
    const alias = path.join(dir, "alias");
    await symlink(work, alias);
    await assert.rejects(promisify(execFile)(process.execPath, [start, "--restart"], {
      env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_WORK: alias },
      timeout: 5000,
    }), /cannot be a symlink/);
    const other = path.join(dir, "other");
    await mkdir(other);
    const sentinel = path.join(other, "keep");
    await writeFile(sentinel, "unrelated");
    const parentAlias = path.join(other, "parent");
    await symlink(dir, parentAlias);
    const refused = (target, pattern) => assert.rejects(promisify(execFile)(process.execPath, [start, "--restart"], {
      env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_WORK: target },
      timeout: 5000,
    }), pattern);
    await refused(path.join(parentAlias, "work"), /Harness work directory locked/);
    await refused(parentAlias + "/../work", /Invalid harness work path/);
    await refused(other, /unmarked harness directory/);
    await writeFile(path.join(other, ".nsc-harness"), await readFile(path.join(work, ".nsc-harness")));
    await symlink(state.home, path.join(other, "paseo-home"));
    const config = path.join(state.home, "config.json");
    const original = await readFile(config, "utf8");
    await refused(other, /cannot be a symlink/);
    assert.equal(await readFile(config, "utf8"), original);
    const retained = path.join(other, "paseo-home");
    await rm(retained);
    await mkdir(retained);
    await link(sentinel, path.join(retained, "config.json"));
    await refused(other, /cannot have hard links/);
    assert.equal(await readFile(sentinel, "utf8"), "unrelated");
    assert.deepEqual(await json(marker), before);
    assert.deepEqual(await json(path.join(work, "state.json")), state);
    const fixtures = path.join(work, "fixtures/taylor");
    const [mention] = (await json(path.join(fixtures, "inbox.json"))).items;
    const opened = await client.invokePluginRpc("buzz-channels", "thread.open", { channel: mention.channel, root: mention.root_id });
    assert.deepEqual(opened, { agentId: id, imported: false });
    const { items } = await json(path.join(fixtures, "thread-items.json"));
    await inbox(state, client);
    history = await timeline();
    assert.deepEqual(history.map((row) => row.id ?? row.callId), items.flatMap((item) => item.burst ? ["burst:" + item.id, item.callId] : [item.callId ?? item.id]));
    for (const row of history) {
      const data = row.data ?? row.metadata.buzz;
      const source = items.find((item) => row.id ? item.id === row.id.replace(/^burst:/, "") : item.callId === row.callId);
      assert.equal(data.name, source.name);
      assert.equal(data.owner, source.owner);
      assert.equal(data.root, state.root);
      assert.equal(data.channel, state.channel);
      if (source.type === "private") assert.equal(data.body ?? data.input ?? data.output, undefined);
      if (row.type === "tool_call") assert.equal(data.owner, (await json(path.join(fixtures, "activity.json"))).viewer);
    }
  });
  // Fail both marker writes against a populated home. No subsequent
  // successful start should be required to clear the failed publication.
  const unrelated = path.join(work, "keep.tmp");
  await writeFile(unrelated, "unrelated");
  for (const target of ["daemon-group.json.tmp", "state.json.tmp"]) {
    await interruptWrite(target, true, work);
    assert.equal(await readFile(unrelated, "utf8"), "unrelated");
  }
  await run(["--restart"], async (state, client, timeline) => {
    assert.equal(state.agentId, id);
    assert.deepEqual(await timeline(), history);
    await inbox(state, client);
    const navigate = () => client.invokePluginRpc("buzz-channels", "thread.open",
      { channel: state.channel, root: state.root, worker: true });
    for (const result of await Promise.all([navigate(), navigate()])) {
      assert.deepEqual(result, { agentId: id, imported: false });
    }
    assert.doesNotMatch(await readFile(path.join(work, "buzz-calls.log"), "utf8"), /acp-prompt|root-prompt/);
    assert.deepEqual(await timeline(), history);
    const replay = await client.fetchAgentTimeline(state.agentId);
    assert.equal(replay.agent.lastUserMessageAt, null, "replay has no local prompt");
    assert.ok(replay.entries.every((entry) => !entry.turnId), "imported history has no local turn");
    const rows = await prompt(state, client, timeline);
    const live = await client.fetchAgentTimeline(state.agentId);
    assert.ok(live.agent.lastUserMessageAt, "a submitted prompt marks the session");
    assert.ok(live.entries.find((entry) => entry.item.text === "Synthetic question")?.turnId);
    assert.deepEqual(rows.slice(0, history.length), history);
    assert.deepEqual(rows.slice(history.length).map((row) => row.type), ["user_message", "plugin"]);
  });
  await run(["--plain"], async (state, client, timeline) => {
    id = state.agentId;
    await writeFile(broken, truncated);
    history = await timeline();
    assert.deepEqual(history.map((row) => row.type), ["assistant_message"]);
  });
  // Pad a real persisted session while the daemon is stopped. Stock
  // rewrites it with indentation after the first rich prompt.
  const agents = path.dirname(broken);
  const relative = (await readdir(agents, { recursive: true })).find((file) => path.basename(file) === `${id}.json`);
  assert.ok(relative);
  const recordPath = path.join(agents, relative);
  const plain = await json(recordPath);
  plain.metadata.entries = { a: { b: { c: { d: { e: Array(500000).fill(0) } } } } };
  plain.metadata.padding = "";
  const limit = 1024 * 1024;
  plain.metadata.padding = "x".repeat(limit - Buffer.byteLength(JSON.stringify(plain)));
  await writeFile(recordPath, JSON.stringify(plain));
  await run(["--restart"], async (state, client, timeline) => {
    assert.equal(state.agentId, id);
    assert.equal(await readFile(broken, "utf8"), truncated);
    assert.deepEqual(await timeline(), history);
    const rows = await prompt(state, client, timeline);
    assert.deepEqual(rows.map((row) => row.type), ["assistant_message", "user_message", "plugin"]);
    history = rows;
  });
  const saved = await readFile(recordPath, "utf8");
  assert.ok(Buffer.byteLength(saved) > 8 * limit);
  assert.match(JSON.parse(saved).persistence.sessionId, /^plugin:/);
  assert.deepEqual(JSON.parse(saved).metadata.entries, plain.metadata.entries);
  await run(["--restart", "--plain"], async (state, client, timeline) => {
    assert.equal(state.agentId, id);
    assert.equal(await readFile(broken, "utf8"), truncated);
    assert.deepEqual(await timeline(), history);
    await client.sendAgentMessage(id, "Rollback check");
    for (let i = 0; i < 100; i++) {
      const calls = await readFile(path.join(work, "buzz-calls.log"), "utf8");
      if (/plain-load[\s\S]*root-prompt/.test(calls.slice(calls.lastIndexOf("structured-load")))) return;
      await sleep(100);
    }
    assert.fail("rollback did not resume plain ACP");
  });
  const rolledBack = await json(recordPath);
  assert.equal(rolledBack.persistence.sessionId, plain.persistence.sessionId);
  assert.deepEqual(rolledBack.metadata.entries, plain.metadata.entries);
  console.log("stock thread import, reload, upgrade and rollback passed");
} finally {
  if (stopped) await rm(dir, { recursive: true, force: true });
}
