// Cold start of the stock Paseo daemon with the real plugin: thread.linked-runs
// registers, reads fail closed until the grant and live activity exist, then
// return the authorized fields. One decision notice per run, decision and
// recipient survives repeated reads, reconnects, retry attempts and a daemon
// restart. Only the Buzz CLI, the OrderUp run API and the grant are synthetic
// (prototype/harness/linked.mjs). Nothing is live.
//   PASEO_TEST_PREFIX=<stock 0.22.4 install, the image daemon> node test-linked-daemon.mjs
import assert from "node:assert/strict";
import { spawn, execFile } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";
import { writeLinked } from "./prototype/harness/linked.mjs";

const prefix = process.env.PASEO_TEST_PREFIX;
if (!prefix) throw new Error("set PASEO_TEST_PREFIX to the stock Paseo install");
const { createHostClient } = await import(pathToFileURL(path.join(prefix, "node_modules/@getpaseo/client/dist/node/index.js")));
const dir = await mkdtemp(path.join(tmpdir(), "linked-daemon-"));
const work = path.join(dir, "work");
const port = String(8000 + Math.floor(Math.random() * 1000));
const harness = path.join(import.meta.dirname, "prototype/harness");

async function harnessRun(flags, check) {
  const proc = spawn(process.execPath, [path.join(harness, "start.mjs"), "--stock-manifest", ...flags], {
    env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_WORK: work, HARNESS_PORT: port, HARNESS_WATCH_INTERVAL_MS: "1000" },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const exited = once(proc, "exit");
  const timer = setTimeout(() => proc.kill("SIGINT"), 150_000);
  const client = createHostClient("127.0.0.1:" + port, { clientId: "test-linked", clientType: "cli" });
  try {
    let output = "";
    for await (const chunk of proc.stdout) {
      output += chunk;
      if (output.includes("Ctrl-C") || output.includes("failed")) break;
    }
    assert.ok(output.includes("Ctrl-C"), "daemon did not start: " + output);
    await client.connect();
    const state = JSON.parse(await readFile(path.join(work, "state.json"), "utf8"));
    const read = () => client.invokePluginRpc("buzz-channels", "thread.linked-runs",
      { parentId: state.agentId, channel: state.channel, root: state.root, generation: 0 });
    await check({ state, read, client });
  } finally {
    clearTimeout(timer);
    await Promise.race([client.close(), sleep(5000)]).catch(() => {});
    proc.kill("SIGINT");
    await exited;
  }
}

const until = async (what, predicate, ms = 30_000) => {
  const deadline = Date.now() + ms;
  for (;;) {
    const value = await what();
    if (predicate(value)) return value;
    if (Date.now() > deadline) throw new Error("timed out; last value " + JSON.stringify(value));
    await sleep(500);
  }
};
const sessions = async (state) => JSON.parse((await promisify(execFile)(path.join(prefix, "node_modules/.bin/paseo"),
  ["agent", "ls", "--json", "--global", "--home", state.home], { timeout: 15_000 })).stdout).length;

try {
  await harnessRun(["--linked", "none"], async ({ state, read, client }) => {
    // Cold start: the method is registered (an unknown one throws) and nothing leaks without a grant.
    assert.equal(await read(), null);
    const before = await sessions(state);
    // The app learns from the activity event whether it may call thread.linked-runs at all.
    let source;
    const activity = client.observePluginRpc("buzz-channels", "channels.activity", {});
    activity.subscribe({ snapshot: () => {}, update: (message) => { source = message.payload.event?.linkedRunSource; } });
    await activity.ready;
    await until(() => source, (value) => value === false);
    await writeLinked(work, "decision");
    const full = await until(read, (r) => r?.snapshots?.length === 2);
    await until(() => source, (value) => value === true, 90_000);
    await activity.release();
    const [a, b] = full.snapshots;
    assert.equal(a.state, "waiting");
    assert.equal(a.decision.id, "window-1");
    assert.equal(a.decision.question, "Ship the sample release at 14:00 UTC Friday?");
    assert.equal(a.blocker, "Waiting on a release window");
    assert.equal(full.bindings[0].decisionId, "window-1");
    assert.equal(b.state, "succeeded");
    assert.equal(b.outcome, "Release notes merged");
    assert.deepEqual(b.allowedActions, ["status"]);
    assert.ok(!JSON.stringify(full).includes("PRIVATE"), "native summaries and logs never cross the RPC");
    // Repeated reads and a reconnect add no session and no second notice.
    for (let i = 0; i < 3; i++) await read();
    const again = createHostClient("127.0.0.1:" + port, { clientId: "test-linked-2", clientType: "cli" });
    await again.connect();
    await again.invokePluginRpc("buzz-channels", "thread.linked-runs", { parentId: state.agentId, channel: state.channel, root: state.root, generation: 1 });
    await again.close();
    await sleep(3000);
    assert.equal(await sessions(state), before);
    // Paseo routes plugin notices to apps, not CLI clients: the sent keys are checked in the state file below.
    // Revocation: the relay denies and the grant is withdrawn.
    await writeLinked(work, "revoked");
    await until(read, (r) => r === null);
    // Retry: attempt 2 with its own decision.
    await writeLinked(work, "retry");
    const retried = await until(read, (r) => r?.bindings?.[0]?.attempt === 2);
    assert.equal(retried.bindings[0].decisionId, "window-2");
    await sleep(3000);
  });
  const saved = JSON.parse(await readFile(path.join(work, "paseo-home", "buzz-linked-decisions.json"), "utf8"));
  assert.equal(saved.sent.length, 2, "one push each for window-1 and window-2");
  assert.ok(!JSON.stringify(saved).includes("Ship the sample"), "no private question in the state file");
  // Restart with the same home: the persisted keys suppress any repeat.
  await harnessRun(["--restart", "--linked", "retry"], async ({ read }) => {
    await until(read, (r) => r?.bindings?.[0]?.decisionId === "window-2");
    await sleep(3000);
  });
  const after = JSON.parse(await readFile(path.join(work, "paseo-home", "buzz-linked-decisions.json"), "utf8"));
  assert.deepEqual(after.sent, saved.sent);
  console.log("test-linked-daemon: ok");
} finally {
  await rm(dir, { recursive: true, force: true });
}
