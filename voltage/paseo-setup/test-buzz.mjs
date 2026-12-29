import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, mkdir, writeFile, rm, access } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL, fileURLToPath } from "node:url";
import { test } from "node:test";

const load = createRequire(join(process.env.PASEO_TEST_PREFIX, "package.json"));
const { build } = load("esbuild");

test("verification cancellation and deadline never launch a child", async t => {
  const root = await mkdtemp(join(tmpdir(), "buzz-verification-test-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  await mkdir(join(root, "bin"));
  const marker = join(root, "launched");
  const helper = `#!${process.execPath}\nrequire('node:fs').writeFileSync(${JSON.stringify(marker)},'launched');\n`;
  await writeFile(join(root, "bin/buzz"), helper, { mode: 0o700 });
  const output = join(root, "runner.mjs");
  await build({
    entryPoints: [fileURLToPath(new URL("./server/buzz.ts", import.meta.url))],
    outfile: output, bundle: true, platform: "node", format: "esm",
    define: { "performance.now": "globalThis.__testNow" },
    plugins: [{ name: "slow-filesystem", setup(builder) {
      builder.onLoad({ filter: /release\.json$/ }, () => ({ loader: "json", contents: JSON.stringify({
        binarySha256: createHash("sha256").update(helper).digest("hex"),
        sourceRevision: "a".repeat(40), platform: process.platform, arch: process.arch,
      }) }));
      builder.onResolve({ filter: /^node:fs\/promises$/ }, args => args.namespace === "metadata" ? null : ({ path: "fsp", namespace: "metadata" }));
      builder.onLoad({ filter: /.*/, namespace: "metadata" }, () => ({ contents: `
        export * from 'node:fs/promises';
        import { stat as realStat, mkdtemp as realMkdtemp } from 'node:fs/promises';
        export async function mkdtemp(path) { if (globalThis.__holdMkdtemp) return new Promise(() => {}); if (globalThis.__failMkdtemp) { await new Promise(resolve => setTimeout(resolve, 80)); throw new Error('PRIVATE_PATH_SENTINEL'); } return realMkdtemp(path); }
        export function stat(path) { return globalThis.__holdStat ? new Promise(() => {}) : realStat(path); }
      ` }));
      builder.onResolve({ filter: /^node:fs$/ }, args => args.namespace === "slow" ? null : ({ path: "fs", namespace: "slow" }));
      builder.onLoad({ filter: /.*/, namespace: "slow" }, () => ({ contents: `
        export { createWriteStream, constants } from 'node:fs';
        import { createReadStream as realRead } from 'node:fs';
        import { Readable } from 'node:stream';
        export function createReadStream(path) { return globalThis.__completeRead ? realRead(path) : new Readable({read() {}}); }
      ` }));
    } }],
  });
  const names = ["BUZZ_PRIVATE_KEY", "BUZZ_AUTH_TAG", "BUZZ_PASEO_OWNER"];
  const previous = names.map(name => process.env[name]);
  t.after(() => names.forEach((name, index) => previous[index] === undefined ? delete process.env[name] : process.env[name] = previous[index]));
  process.env.BUZZ_PRIVATE_KEY = "1".repeat(64);
  delete process.env.BUZZ_AUTH_TAG;
  delete process.env.BUZZ_PASEO_OWNER;
  globalThis.__testNow = () => Date.now();
  t.after(() => { delete globalThis.__testNow; });
  const { runBuzz } = await import(pathToFileURL(output).href);
  const target = { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: root };
  const controller = new AbortController();
  const running = runBuzz([], "", 5000, controller.signal, target);
  setTimeout(() => controller.abort(), 50);
  await assert.rejects(running, error => error.code === "cli_timeout");
  await assert.rejects(access(marker));
  // AbortSignal.timeout uses an unreferenced timer; retain an event-loop handle.
  const keepAlive = setInterval(() => {}, 1000);
  try { await assert.rejects(runBuzz([], "", 50, new AbortController().signal, target)); }
  finally { clearInterval(keepAlive); }
  await assert.rejects(access(marker));
  globalThis.__holdStat = true;
  const metadataKeepAlive = setInterval(() => {}, 1000);
  try { await assert.rejects(runBuzz([], "", 50, new AbortController().signal, target), error => error.code === "cli_timeout"); }
  finally { clearInterval(metadataKeepAlive); delete globalThis.__holdStat; }
  await assert.rejects(access(marker));
  globalThis.__holdMkdtemp = true;
  const directoryKeepAlive = setInterval(() => {}, 1000);
  try { await assert.rejects(runBuzz([], "", 50, new AbortController().signal, target), error => error.code === "cli_timeout"); }
  finally { clearInterval(directoryKeepAlive); delete globalThis.__holdMkdtemp; }
  await assert.rejects(access(marker));
  globalThis.__failMkdtemp = true;
  try { await assert.rejects(runBuzz([], "", 50, new AbortController().signal, target), error => error.code === "cli_timeout" && !error.message.includes("PRIVATE_PATH_SENTINEL")); }
  finally { delete globalThis.__failMkdtemp; }
  await assert.rejects(access(marker));
  // Let the simulated clock expire before launch without racing real staging I/O.
  // Only replace the verification deadline. Cleanup still uses a real timer.
  const deadline = t.mock.method(AbortSignal, "timeout", () => new AbortController().signal, { times: 1 });
  globalThis.__completeRead = true;
  let ticks = 0;
  globalThis.__testNow = () => ticks++ === 0 ? 0 : 100;
  try { await assert.rejects(runBuzz([], "", 50, new AbortController().signal, target), /timed out before launch/); }
  finally {
    deadline.mock.restore();
    delete globalThis.__completeRead;
    delete globalThis.__testNow;
  }
  await assert.rejects(access(marker));
});

test("a CLI the system stops or that does not match is a coded start failure, apart from its own exits; it derives public keys", async t => {
  const root = await mkdtemp(join(tmpdir(), "buzz-start-test-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  await mkdir(join(root, "bin"));
  const output = join(root, "runner.mjs");
  const release = { sourceRevision: "a".repeat(40), binarySha256: "", platform: process.platform, arch: process.arch };
  globalThis.__testRelease = release;
  t.after(() => { delete globalThis.__testRelease; });
  await build({
    entryPoints: [fileURLToPath(new URL("./server/buzz.ts", import.meta.url))],
    outfile: output, bundle: true, platform: "node", format: "esm",
    plugins: [{ name: "release", setup(builder) {
      builder.onLoad({ filter: /release\.json$/ }, () => ({ loader: "js", contents: "export default globalThis.__testRelease;" }));
    } }],
  });
  const names = ["BUZZ_PRIVATE_KEY", "BUZZ_AUTH_TAG", "BUZZ_PASEO_OWNER"];
  const previous = names.map(name => process.env[name]);
  t.after(() => names.forEach((name, index) => previous[index] === undefined ? delete process.env[name] : process.env[name] = previous[index]));
  process.env.BUZZ_PRIVATE_KEY = "1".repeat(64);
  delete process.env.BUZZ_AUTH_TAG;
  delete process.env.BUZZ_PASEO_OWNER;
  const { runBuzz, derivePublicKey, CliStartError } = await import(pathToFileURL(output).href);
  const target = { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: root };
  const install = async (body) => {
    const helper = `#!${process.execPath}\n${body}\n`;
    await writeFile(join(root, "bin/buzz"), helper, { mode: 0o700 });
    release.binarySha256 = createHash("sha256").update(helper).digest("hex");
  };
  const start = (timeout = 10_000) => runBuzz(["paseo", "onboarding"], "", timeout, new AbortController().signal, target);
  const coded = (code) => (error) => error instanceof CliStartError && error.code === code && error.message.endsWith(`(code: ${code})`);

  // macOS stops a file it refuses to run with a signal; that is not a relay failure.
  await install("process.kill(process.pid, 'SIGKILL');");
  await assert.rejects(start(), coded("cli_signal"));
  // A CLI that ran and exited with an error is the caller's to classify.
  await install("process.stderr.write('relay_membership_required'); process.exit(3);");
  assert.deepEqual(await start(), { code: 3, stdout: "", stderr: "relay_membership_required" });
  // This module's own deadline is a timeout, never a system stop.
  await install("setTimeout(() => {}, 60_000);");
  await assert.rejects(start(300), error => coded("cli_timeout")(error) && error.message.includes("before retrying a write"));
  // A bundle from another release, or a missing one, cannot start.
  await install("process.exit(0);");
  release.binarySha256 = "0".repeat(64);
  await assert.rejects(start(), coded("cli_mismatch"));
  await rm(join(root, "bin/buzz"));
  await assert.rejects(start(), coded("cli_unreadable"));
  // Public keys come from the CLI's local `paseo identity`, with the key only in its environment.
  const key = "ab".repeat(32);
  const derived = (failure) => (error) => { assert.deepEqual(error.failure, failure); return true; };
  await install(`if (JSON.stringify(process.argv.slice(2)) !== '["--format","json","paseo","identity"]' || process.env.BUZZ_PRIVATE_KEY !== "${key}") process.exit(9);
console.log(JSON.stringify({ pubkey: "cd".repeat(32) }));`);
  assert.equal(await derivePublicKey(key, target, new AbortController().signal), "cd".repeat(32));
  await install("process.stderr.write(JSON.stringify({ error: 'key', message: 'invalid BUZZ_PRIVATE_KEY: bad scalar' })); process.exit(1);");
  await assert.rejects(derivePublicKey(key, target, new AbortController().signal), derived({ code: "invalid_key" }));
  for (const body of ["console.log('not json');", "console.log(JSON.stringify({ pubkey: 'short' }));", "process.exit(4);"]) {
    await install(body);
    await assert.rejects(derivePublicKey(key, target, new AbortController().signal), derived({ code: "derive_failed" }));
  }
  await install("process.kill(process.pid, 'SIGKILL');");
  await assert.rejects(derivePublicKey(key, target, new AbortController().signal), derived({ code: "cli_start", cli: "cli_signal" }));
  release.binarySha256 = "0".repeat(64);
  await assert.rejects(derivePublicKey(key, target, new AbortController().signal), derived({ code: "cli_start", cli: "cli_mismatch" }));

  // Node's child_process debug logger prints spawn environments: no key is passed while it is on.
  const { childProcessDebugLogging } = await import(pathToFileURL(output).href);
  for (const [value, on] of [["", false], ["child_process", true], ["net,CHILD_PROCESS", true], ["child*", true], ["*", true], ["child", false], ["http,net", false]]) {
    assert.equal(childProcessDebugLogging(value), on, value);
  }
  await install(`require("node:fs").writeFileSync(${JSON.stringify(join(root, "launched"))}, "yes");`);
  const debug = process.env.NODE_DEBUG;
  process.env.NODE_DEBUG = "child_process";
  try {
    await assert.rejects(start(), coded("cli_debug_logging"));
    await assert.rejects(derivePublicKey(key, target, new AbortController().signal), derived({ code: "cli_start", cli: "cli_debug_logging" }));
  } finally {
    if (debug === undefined) delete process.env.NODE_DEBUG; else process.env.NODE_DEBUG = debug;
  }
  await assert.rejects(access(join(root, "launched")));

  // Without a bundle the CLI comes from PATH; a host without one cannot start it.
  await rm(join(root, "bin/buzz"));
  const path = process.env.PATH;
  t.after(() => { process.env.PATH = path; });
  release.binarySha256 = null;
  process.env.PATH = join(root, "bin");
  await assert.rejects(start(), coded("cli_missing"));
});

test("cleanup failure warns separately and preserves successful writes, exits and exceptions", { timeout: 20_000 }, async t => {
  const root = await mkdtemp(join(tmpdir(), "buzz-cleanup-test-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  await mkdir(join(root, "bin"));
  const keepAlive = setInterval(() => {}, 1000);
  t.after(() => clearInterval(keepAlive));
  const writes = join(root, "writes");
  const helper = `#!${process.execPath}\nrequire('node:fs').appendFileSync(${JSON.stringify(writes)}, 'write\\n');
if (process.argv.includes('signal')) process.kill(process.pid, 'SIGKILL');
if (process.argv.includes('failure')) { process.stderr.write('original failure'); process.exit(4); }
process.stdout.write('{"enrolled":true}');\n`;
  await writeFile(join(root, "bin/buzz"), helper, { mode: 0o700 });
  const output = join(root, "runner.mjs");
  await build({
    entryPoints: [fileURLToPath(new URL("./server/buzz.ts", import.meta.url))],
    outfile: output, bundle: true, platform: "node", format: "esm",
    plugins: [{ name: "cleanup-filesystem", setup(builder) {
      builder.onLoad({ filter: /release\.json$/ }, () => ({ loader: "json", contents: JSON.stringify({
        binarySha256: createHash("sha256").update(helper).digest("hex"),
        sourceRevision: "a".repeat(40), platform: process.platform, arch: process.arch,
      }) }));
      builder.onResolve({ filter: /^node:fs\/promises$/ }, args => args.namespace === "cleanup" ? null : ({ path: "fsp", namespace: "cleanup" }));
      builder.onLoad({ filter: /.*/, namespace: "cleanup" }, () => ({ contents: `
        export * from 'node:fs/promises';
        import { rm as realRm, mkdtemp as realMkdtemp } from 'node:fs/promises';
        export async function mkdtemp(path) { if (globalThis.__deferCreation) await new Promise(resolve => { globalThis.__releaseCreation = resolve; }); return realMkdtemp(path); }
        export async function rm(path, options) {
          if (globalThis.__holdCleanup) await new Promise(resolve => { globalThis.__releaseCleanup = resolve; });
          await realRm(path, options);
          if (!globalThis.__holdCleanup) throw new Error('PRIVATE_CLEANUP_PATH_AND_CREDENTIAL');
        }
      ` }));
    } }],
  });
  const names = ["BUZZ_PRIVATE_KEY", "BUZZ_AUTH_TAG", "BUZZ_PASEO_OWNER"];
  const previous = names.map(name => process.env[name]);
  t.after(() => {
    names.forEach((name, index) => previous[index] === undefined ? delete process.env[name] : process.env[name] = previous[index]);
    globalThis.__releaseCleanup?.();
    delete globalThis.__holdCleanup; delete globalThis.__releaseCleanup;
  });
  process.env.BUZZ_PRIVATE_KEY = "1".repeat(64);
  delete process.env.BUZZ_AUTH_TAG; delete process.env.BUZZ_PASEO_OWNER;
  const warnings = [];
  t.mock.method(console, "warn", message => warnings.push(message));
  const { runBuzz, cleanupWarningPending } = await import(pathToFileURL(output).href);
  const target = { enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: root };
  const run = action => runBuzz(["paseo", action], "", 10_000, new AbortController().signal, target);
  assert.equal(cleanupWarningPending(), false);
  assert.deepEqual(await run("setup"), { code: 0, stdout: '{"enrolled":true}', stderr: "" });
  assert.equal(cleanupWarningPending(), true);
  assert.deepEqual(await run("failure"), { code: 4, stdout: "", stderr: "original failure" });
  await assert.rejects(run("signal"), error => error.code === "cli_signal" && error.message.includes("system stopped"));
  globalThis.__holdCleanup = true;
  const started = performance.now();
  assert.deepEqual(await run("setup"), { code: 0, stdout: '{"enrolled":true}', stderr: "" });
  assert.ok(performance.now() - started < 8_000, "cleanup cannot hold the command outcome indefinitely");
  globalThis.__releaseCleanup();
  assert.deepEqual(warnings, Array(4).fill("buzz-setup warning: cli_cleanup"));
  // Creation can finish after cancellation. Its detached cleanup is bounded
  // and must warn too, without replacing the original cancellation exception.
  globalThis.__deferCreation = true;
  const cancelled = new AbortController();
  const late = runBuzz(["paseo", "setup"], "", 10_000, cancelled.signal, target);
  const rejected = assert.rejects(late, error => error.code === "cli_timeout");
  for (let tries = 0; !globalThis.__releaseCreation && tries < 100; tries++) await new Promise(resolve => setImmediate(resolve));
  assert.equal(typeof globalThis.__releaseCreation, "function");
  cancelled.abort();
  await rejected;
  delete globalThis.__releaseCleanup;
  globalThis.__releaseCreation();
  for (let tries = 0; !globalThis.__releaseCleanup && tries < 100; tries++) await new Promise(resolve => setTimeout(resolve, 10));
  assert.equal(typeof globalThis.__releaseCleanup, "function");
  await new Promise(resolve => setTimeout(resolve, 5_100));
  assert.deepEqual(warnings, Array(5).fill("buzz-setup warning: cli_cleanup"));
  globalThis.__releaseCleanup();
  delete globalThis.__deferCreation; delete globalThis.__releaseCreation;
  const { readFile } = await import("node:fs/promises");
  assert.equal((await readFile(writes, "utf8")).trim().split("\n").length, 4, "each invocation launches once; cleanup never retries enrollment");
});
