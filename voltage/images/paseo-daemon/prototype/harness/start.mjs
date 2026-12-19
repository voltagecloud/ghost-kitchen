#!/usr/bin/env node
// Prototype harness: a stock Paseo 0.21.3 daemon on localhost that serves its
// bundled web UI, with the worktree's buzz-channels plugin loaded and fed
// only synthetic data (fake `buzz` on PATH, no relay, no real `buzz`).
//
//   node start.mjs [--scenario taylor|graham|morgan|guest|crowded|paused] [--no-open] [--stock-manifest] [--plain]
//
// Environment:
//   PASEO_PREFIX              Paseo install (default /home/agent/paseo-0.21.3)
//   HARNESS_WORK              scratch directory, recreated on each start
//                             (default $TMPDIR/buzz-nsc-harness)
//   HARNESS_PORT              daemon port (default 6767)
//   HARNESS_CONTROL_LAG_SECS  how long the fake relay takes to carry a Pause
//                             or Resume (default 20)
//
// It regenerates the scenarios (fixtures/make.mjs), opens the scenario's
// thread through the plugin's own `thread.open` RPC, and writes
// $HARNESS_WORK/state.json for walk.mjs. Ctrl-C stops the daemon.
import { writeFixtures } from "./fixtures/make.mjs";
import { ORIGIN, files as linkedFiles, serveOrderUp, writeLinked } from "./linked.mjs";
import { buzzProviders } from "../../providers.mjs";
import { adaptThreadRecords } from "../../channels/server/thread-records.mjs";
import { spawn, execFile } from "node:child_process";
import { mkdir, readFile, rm, rmdir, writeFile, chmod, appendFile, rename, lstat, realpath } from "node:fs/promises";
import { existsSync, mkdirSync, rmdirSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

const here = path.dirname(fileURLToPath(import.meta.url));
const channels = path.resolve(here, "../../channels");
const prefix = process.env.PASEO_PREFIX ?? "/home/agent/paseo-0.21.3";
const paseoBin = path.join(prefix, "node_modules", ".bin");
const requested = process.env.HARNESS_WORK ?? path.join(tmpdir(), "buzz-nsc-harness");
const port = Number(process.env.HARNESS_PORT ?? 6767);
const plain = process.argv.includes("--plain");
const stockManifest = process.argv.includes("--stock-manifest");
// `--scenario <name>` reads fixtures/<name>/ (see fixtures/make.mjs); `--no-open` leaves the
// thread for the app to open, for example from Buzz mentions.
const scenario = process.argv.includes("--scenario") ? process.argv[process.argv.indexOf("--scenario") + 1] : "taylor";
const noOpen = process.argv.includes("--no-open");
// `--linked [phase]` adds synthetic OrderUp linked runs (see linked.mjs); the default phase is `decision`.
const linked = process.argv.includes("--linked");
const linkedPhase = linked && /^[a-z]+$/.test(process.argv[process.argv.indexOf("--linked") + 1] ?? "")
  ? process.argv[process.argv.indexOf("--linked") + 1] : "decision";
// Resolve the parent once so aliases share the same lock and cleanup paths.
if (!requested || requested.split(path.sep).includes("..")) throw new Error("Invalid harness work path");
const resolved = path.resolve(requested);
if (resolved === path.parse(resolved).root) throw new Error("Invalid harness work path");
await mkdir(path.dirname(resolved), { recursive: true });
const work = path.join(await realpath(path.dirname(resolved)), path.basename(resolved));
const lock = work + ".lock";
async function checkPath(file) {
  const info = await lstat(file).catch((error) => {
    if (error.code !== "ENOENT") throw error;
  });
  if (info?.isSymbolicLink()) throw new Error("Harness path cannot be a symlink");
  if (info?.isFile() && info.nlink !== 1) throw new Error("Harness file cannot have hard links");
  return info;
}
let daemon;
let cancelled = false;
// Let outstanding filesystem operations finish under the lock. Fixture
// generation runs in this process, so no writer can outlive cancellation.
function cancel() {
  cancelled = true;
  if (daemon) void shutdown();
}
process.on("SIGINT", cancel);
process.on("SIGTERM", cancel);
function checkpoint() {
  if (cancelled) process.exit(1);
}

await checkPath(work);
try {
  mkdirSync(lock, { mode: 0o700 });
} catch (error) {
  if (error.code !== "EEXIST") throw error;
  throw new Error(`Harness work directory locked. Only remove ${lock} after verifying the previous harness has stopped.`);
}
process.on("exit", () => rmdirSync(lock));
const home = path.join(work, "paseo-home"), userHome = path.join(work, "home"), stubs = path.join(work, "stubs");
const log = path.join(work, "buzz-calls.log"), daemonLog = path.join(work, "daemon.log");
// Only reuse directories created by this harness.
const marker = path.join(work, ".nsc-harness");
const identity = "buzz native shared conversation harness\n";
if (await checkPath(work)) {
  if (!(await checkPath(marker))?.isFile() || await readFile(marker, "utf8") !== identity) {
    throw new Error("Refusing to reuse an unmarked harness directory");
  }
}
// Never signal an unverified PID from a stale state file. Wait for the
// previous process group to exit before touching the retained home.
const pidFile = path.join(work, "daemon-group.json");
const prior = existsSync(pidFile) ? pidFile : path.join(work, "state.json");
if (await checkPath(prior)) {
  const { daemonPid } = JSON.parse(await readFile(prior, "utf8"));
  if (!Number.isSafeInteger(daemonPid) || daemonPid <= 1) throw new Error("Invalid prior harness PID");
  for (let n = 0; ; n++) {
    checkpoint();
    try { process.kill(-daemonPid, 0); }
    catch (error) { if (error.code === "ESRCH") break; throw error; }
    if (n >= 100) throw new Error("Previous harness daemon still running. Stop it before restarting.");
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}
checkpoint();
const fixtureRoot = path.join(work, "fixtures");
const restart = process.argv.includes("--restart");
if (!existsSync(work)) {
  await mkdir(work);
  try {
    await writeFile(marker, identity, { flag: "wx" });
  } catch (error) {
    // Never recursively remove a directory after a failed ownership write.
    if (error.code !== "EEXIST") await rm(marker, { force: true });
    await rmdir(work);
    throw error;
  }
}
checkpoint();
// Remove only harness-owned paths. Keep unrelated siblings and the marker.
for (const file of [home, userHome, stubs, fixtureRoot, daemonLog, log, pidFile,
  path.join(work, "state.json"), path.join(work, "controls.json"), path.join(work, "viewer-guest"), pidFile + ".tmp", path.join(work, "state.json.tmp"),
  ...Object.values(linkedFiles(work)).filter((file) => !file.endsWith("state.json"))]) {
  checkpoint();
  await checkPath(file);
  if (!restart || file === fixtureRoot || file === stubs || file.endsWith(".tmp")) {
    await rm(file, { recursive: [home, userHome, stubs, fixtureRoot].includes(file), force: true });
  }
}
await checkPath(path.join(home, "config.json"));
await checkPath(path.join(home, "agents"));
await checkPath(path.join(userHome, "workspaces"));
checkpoint();
await writeFixtures(fixtureRoot);
checkpoint();
if (!/^[a-z]+$/.test(scenario)) throw new Error("Invalid scenario");
const fixtures = path.join(fixtureRoot, scenario);
const activity = JSON.parse(await readFile(path.join(fixtures, "activity.json"), "utf8"));
const OWNER = activity.viewer;
const [firstChannel] = activity.channels;
const [firstThread] = firstChannel.threads;
await Promise.all([home, stubs, ...activity.channels.map((c) => path.join(userHome, "workspaces", c.directory))].map((dir) => mkdir(dir, { recursive: true })));

await adaptThreadRecords(home, !plain);
// The fake `buzz`; nothing else named buzz is reachable from the daemon's PATH.
await writeFile(path.join(stubs, "buzz"), `#!/bin/sh\nexec "${process.execPath}" "${path.join(here, "fake-buzz.mjs")}" "$@"\n`);
await chmod(path.join(stubs, "buzz"), 0o755);

await writeFile(path.join(home, "config.json"), JSON.stringify({
  version: 1,
  daemon: { listen: `127.0.0.1:${port}`, relay: { enabled: false } },
  features: { webUi: { enabled: true }, dictation: { enabled: false }, voiceMode: { enabled: false } },
  agents: { providers: buzzProviders([], OWNER, [], !plain) },
  pluginsEnabled: true,
  plugins: { "buzz-channels": { source: "directory", path: channels, enabled: true } },
}, null, 2));

// A PATH without the real buzz: the stub first, then system dirs that do not hold it.
const systemPath = (process.env.PATH ?? "").split(":").filter((dir) => dir && !dir.startsWith(stubs))
  .filter((dir) => !existsSync(path.join(dir, "buzz")));
const env = {
  ...Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(BUZZ_|PASEO_|NOSTR_)/.test(key))),
  PATH: [stubs, paseoBin, path.dirname(process.execPath), ...systemPath].join(":"),
  HOME: userHome,
  PASEO_HOME: home,
  BUZZ_PASEO_OWNER: OWNER,
  HARNESS_FIXTURES: fixtures,
  HARNESS_LOG: log,
  HARNESS_STATE: work,
  // Plain mode leaves the flag unset and uses the shipped ACP provider.
  ...(plain ? {} : { BUZZ_PASEO_PLUGIN_PROVIDERS: "1" }),
  ...Object.fromEntries(Object.keys(process.env).filter((key) => key.startsWith("ORDER_UP_")).map((key) => [key, undefined])),
  // Shortens the plugin's minute-long watch and decision passes for daemon tests (at least 1 s).
  ...(process.env.HARNESS_WATCH_INTERVAL_MS ? { BUZZ_PASEO_WATCH_INTERVAL_MS: process.env.HARNESS_WATCH_INTERVAL_MS } : {}),
  ...(linked ? {
    ORDER_UP_SERVER_API: "http://127.0.0.1:8741",
    ORDER_UP_AUTHENTICATED_LOGBOOK_ORIGIN: ORIGIN,
    ORDER_UP_LINKED_RUNS_FILE: linkedFiles(work).grant,
  } : {}),
  ...(stockManifest ? {} : {
    NODE_OPTIONS: `${process.env.NODE_OPTIONS ?? ""} --require ${path.join(here, "manifest-override.cjs")}`.trim(),
    HARNESS_MANIFEST_TARGET: path.join(channels, "paseo-plugin.json"),
    HARNESS_MANIFEST_REPLACEMENT: path.join(here, "paseo-plugin.json"),
  }),
};

let cli;
async function paseo(args) {
  if (stopping) throw new Error("Harness stopping");
  cli = promisify(execFile)(path.join(paseoBin, "paseo"), [...args, "--home", home], { env, cwd: work, timeout: 15000, killSignal: "SIGKILL" });
  try { return (await cli).stdout; }
  finally { cli = undefined; }
}
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

checkpoint();
const orderUp = linked ? await serveOrderUp(work) : null;
process.on("exit", () => orderUp?.close());
console.log(`harness: work dir ${work}`);
daemon = spawn(path.join(paseoBin, "paseo"), ["daemon", "run", "--home", home], { env, cwd: work, stdio: ["ignore", "pipe", "pipe"], detached: true });
for (const stream of [daemon.stdout, daemon.stderr]) stream.on("data", (chunk) => appendFile(daemonLog, chunk).catch(() => {}));
let stopping;
let publishing;
async function publish(file, value) {
  if (stopping) throw new Error("Harness stopping");
  publishing = writeFile(file + ".tmp", JSON.stringify(value, null, 2), { flag: "wx" })
    .then(() => rename(file + ".tmp", file));
  await publishing;
  publishing = undefined;
}
function shutdown(status = 0) {
  stopping ??= stopGroup(status).catch((error) => {
    console.error("harness: shutdown failed", error);
    process.exit(1);
  });
  return stopping;
}
async function stopGroup(status) {
  if (cli) {
    cli.child.kill("SIGKILL");
    await cli.catch(() => {});
  }
  // Only signal the group we spawned. Do not release the home while
  // detached bridge processes in that group are still shutting down.
  for (let n = 0; n < 150; n++) {
    try { process.kill(-daemon.pid, n === 0 ? "SIGTERM" : n === 100 ? "SIGKILL" : 0); }
    catch (error) {
      if (error.code !== "ESRCH") throw error;
      // Do not release the home until startup can no longer publish state.
      const failures = [];
      await publishing?.catch(error => failures.push(error));
      // A short write can create a temporary file even when writeFile
      // rejects. Drain it before unlinking anything. Preserve the PID
      // record if cleanup itself fails so the next start checks the group.
      const state = path.join(work, "state.json");
      const cleaned = await Promise.allSettled([state, state + ".tmp", pidFile + ".tmp"]
        .map(file => rm(file, { force: true })));
      for (const result of cleaned) if (result.status === "rejected") failures.push(result.reason);
      if (cleaned.every(result => result.status === "fulfilled")) {
        await rm(pidFile, { force: true }).catch(error => failures.push(error));
      }
      if (failures.length) throw new AggregateError(failures, "Harness marker publication or cleanup failed");
      process.exit(status);
    }
    await sleep(100);
  }
  throw new Error("Paseo daemon group did not stop");
}
daemon.on("exit", (code) => {
  if (!stopping) {
    console.error(`harness: daemon exited (${code}); see ${daemonLog}`);
    void shutdown(1);
  }
});

try {
  await publish(pidFile, { daemonPid: daemon.pid });
  let plugin = null;
  for (let n = 0; n < 240; n++) {
    try {
      plugin = JSON.parse(await paseo(["plugin", "ls", "--json"])).find((entry) => entry.id === "buzz-channels") ?? null;
      if (plugin && plugin.status !== "starting" && plugin.status !== "compiling") break;
    } catch { /* Not ready yet. */ }
    await sleep(500);
  }
  console.log(`harness: plugin buzz-channels: ${JSON.stringify(plugin)}`);
  if (plugin?.status !== "running") {
    throw new Error("plugin is not running");
  }

  // Open the fixture thread the way the app does: the plugin's thread.open RPC.
  const clientEntry = pathToFileURL(path.join(prefix, "node_modules/@getpaseo/client/dist/node/index.js")).href;
  const { createHostClient } = await import(clientEntry);
  const client = createHostClient(`127.0.0.1:${port}`, { clientId: `harness-${process.pid}`, clientType: "cli" });
  await client.connect();
  let opened = null;
  const sessions = [];
  if (!noOpen) {
    // The active thread first, then each quiet one, as their own tabs.
    for (const thread of [firstThread, ...(firstChannel.quiet ?? [])]) {
      try {
        const result = await client.invokePluginRpc("buzz-channels", "thread.open",
          { channel: firstChannel.channel, root: thread.root, directory: firstChannel.directory });
        opened ??= result;
        sessions.push({ root: thread.root, agentId: result.agentId, quiet: thread !== firstThread });
      } catch (error) {
        console.error(`harness: thread.open failed: ${error.message}; fake buzz calls ${log}, daemon log ${daemonLog}`);
        throw error;
      }
    }
  }
  await client.close?.();
  const agentId = opened?.agentId ?? null;
  const workspace = path.join(userHome, "workspaces", firstChannel.directory);
  const { serverId } = JSON.parse(await paseo(["status", "--json"]));
  const url = `http://127.0.0.1:${port}/`;
  const sessionUrl = agentId ? `${url}h/${encodeURIComponent(serverId)}/agent/${encodeURIComponent(agentId)}` : null;
  for (const session of sessions) session.url = `${url}h/${encodeURIComponent(serverId)}/agent/${encodeURIComponent(session.agentId)}`;
  const state = { scenario, sessions, url, sessionUrl, serverId, daemonPid: daemon.pid, port, home, work, agentId, workspace, channel: firstChannel.channel, root: firstThread.root, opened };
  await publish(path.join(work, "state.json"), state);
  if (linked && agentId) {
    await writeLinked(work, linkedPhase);
    console.log(`harness: linked runs (${linkedPhase}); change with node linked.mjs ${work} <phase>`);
  }
  console.log(`harness: thread session ${agentId} (${JSON.stringify(opened)})`);
  console.log(`harness: web UI ${url}`);
  console.log(`harness: session ${sessionUrl}`);
  console.log(`harness: state ${path.join(work, "state.json")}; fake buzz calls ${log}; daemon log ${daemonLog}`);
  console.log("harness: Ctrl-C stops the daemon");
} catch {
  console.error(`harness: startup failed; see ${daemonLog}`);
  await shutdown(1);
}
