import assert from "node:assert/strict";
import { mkdir, mkdtemp, readFile, readdir, rm, stat, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

// The personal host's shared channel reconcile, against a fake Ghost Kitchen CLI and a fake paseo CLI.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const { build } = createRequire(join(prefix, "package.json"))("esbuild");
const root = await mkdtemp(join(tmpdir(), "buzz-shared-workspaces-test-"));
after(() => rm(root, { recursive: true, force: true }));
const outfile = join(root, "shared.mjs");
await build({
  entryPoints: [fileURLToPath(new URL("./server/shared-workspaces.ts", import.meta.url))],
  outfile, bundle: true, platform: "node", format: "esm", logLevel: "error",
});
const { reconcileShared, createSharedReconciler, sharedStateStore, sharedLabel, createPaseoExec, paseoCandidates, CLI_MISSING } = await import(pathToFileURL(outfile).href);

const A = "11111111-1111-4111-8111-111111111111";
const B = "22222222-2222-4222-8222-222222222222";
const KEY = { owner: "f".repeat(64), relay: "wss://relay.example" };
const entry = (channel, name = "Payments") => ({ channel, directory: `@${channel}`, name, can_post: true });
const list = (shared, workspaces = []) => JSON.stringify({ workspaces, shared });

async function host() {
  const dir = await mkdtemp(join(root, "host-"));
  const home = join(dir, "home");
  await mkdir(home);
  const state = { projects: [], created: [], renames: [], listOutput: "", listCode: 0, calls: [] };
  const run = async (args) => { state.calls.push(args); return { code: state.listCode, stdout: state.listOutput }; };
  const exec = async (args) => {
    if (args[0] === "--version") return state.cliMissing ? { code: CLI_MISSING, stdout: "" } : { code: 0, stdout: "0.21.3" };
    if (args[1] === "ls") return { code: 0, stdout: JSON.stringify(state.projects) };
    if (args[1] === "create") {
      state.created.push(args[2]);
      state.projects.push({ projectId: `p${state.projects.length}`, name: args[2].split("/").pop(), path: args[2] });
      return { code: 0, stdout: "{}" };
    }
    if (args[1] === "rename") {
      state.renames.push(args);
      const id = args.includes("--reset") ? args[3] : args[4];
      const project = state.projects.find((p) => p.projectId === id);
      project.name = args.includes("--reset") ? project.path.split("/").pop() : args[5];
      return { code: 0, stdout: "{}" };
    }
    throw new Error(`unexpected ${args}`);
  };
  const store = sharedStateStore(join(dir, "config"));
  const go = () => reconcileShared({ run, exec, home, key: KEY, store });
  return { dir, home, state, go, store, run, exec, workspaces: join(home, "workspaces") };
}

test("creates a 0700 folder per shared channel, registers it and labels it with the channel name", async () => {
  const h = await host();
  h.state.listOutput = list([entry(A, "Payments")]);
  assert.deepEqual(await h.go(), { state: "synced", shared: 1 });
  assert.deepEqual(h.state.calls[0], ["paseo", "workspace", "list", "--with-shared"]);
  const folder = join(h.workspaces, `@${A}`);
  assert.equal((await stat(folder)).mode & 0o777, 0o700);
  assert.deepEqual(h.state.created, [folder]);
  assert.deepEqual(h.state.renames[0].slice(-2), [h.state.projects[0].projectId, "Payments"]);
  assert.equal(h.state.projects[0].name, "Payments");
  const file = (await readdir(join(h.dir, "config"))).find((f) => f.startsWith("shared-workspaces-"));
  assert.equal((await stat(join(h.dir, "config", file))).mode & 0o777, 0o600);
  assert.equal((await stat(join(h.dir, "config"))).mode & 0o777, 0o700);
  // A second tick registers and renames nothing.
  await h.go();
  assert.equal(h.state.created.length, 1);
  assert.equal(h.state.renames.length, 1);
});

test("a pre-existing shared folder is made private", async () => {
  const h = await host();
  const folder = join(h.workspaces, `@${A}`);
  await mkdir(folder, { recursive: true, mode: 0o755 });
  const { chmod } = await import("node:fs/promises");
  await chmod(folder, 0o755);
  h.state.listOutput = list([entry(A)]);
  await h.go();
  assert.equal((await stat(folder)).mode & 0o777, 0o700);
});

test("a hand-set Paseo name is not overwritten", async () => {
  const h = await host();
  h.state.listOutput = list([entry(A, "Payments")]);
  await h.go();
  h.state.projects[0].name = "My name";
  h.state.listOutput = list([entry(A, "Renamed")]);
  await h.go();
  assert.equal(h.state.projects[0].name, "My name");
});

test("a retired channel leaves the active state and keeps its files", async () => {
  const h = await host();
  h.state.listOutput = list([entry(A), entry(B)]);
  await h.go();
  await writeFile(join(h.workspaces, `@${A}`, "notes.txt"), "mine");
  h.state.listOutput = list([entry(B)]);
  assert.deepEqual(await h.go(), { state: "synced", shared: 1 });
  assert.equal(await readFile(join(h.workspaces, `@${A}`, "notes.txt"), "utf8"), "mine");
  assert.deepEqual((await h.store.load(KEY)).directories, [`@${B}`]);
  // An empty retired folder is removed.
  h.state.listOutput = list([]);
  await h.go();
  assert.deepEqual(await readdir(h.workspaces), [`@${A}`]);
  assert.deepEqual((await h.store.load(KEY)).directories, []);
});

test("a failed or malformed list changes nothing", async () => {
  const h = await host();
  h.state.listOutput = list([entry(A)]);
  await h.go();
  const before = JSON.stringify(await h.store.load(KEY));
  h.state.listCode = 1;
  h.state.listOutput = list([]);
  assert.deepEqual(await h.go(), { state: "read_failed" });
  h.state.listCode = 0;
  h.state.listOutput = "not json";
  assert.deepEqual(await h.go(), { state: "read_failed" });
  assert.equal(JSON.stringify(await h.store.load(KEY)), before);
  assert.deepEqual(await readdir(h.workspaces), [`@${A}`]);
});

test("an older CLI without --with-shared changes nothing for shared channels", async () => {
  const h = await host();
  h.state.listOutput = list([entry(A)]);
  await h.go();
  h.state.listOutput = JSON.stringify([{ name: "x", directory: "x", sources: [] }]);
  assert.deepEqual(await h.go(), { state: "unchanged" });
  h.state.listCode = 2; // The flag is rejected outright.
  assert.deepEqual(await h.go(), { state: "read_failed" });
  assert.deepEqual((await h.store.load(KEY)).directories, [`@${A}`]);
  assert.equal(h.state.created.length, 1);
});

test("malicious or malformed entries reject the whole list before anything is created", async () => {
  const bad = [
    { ...entry(A), directory: "@../../etc" },
    { ...entry(A), directory: "../x" },
    { ...entry(A), channel: "../x", directory: "@../x" },
    { ...entry("ABCDEF01-1111-4111-8111-111111111111") },
    { ...entry(A), name: 5 },
    { ...entry(A), can_post: "yes" },
  ];
  for (const shared of bad) {
    const h = await host();
    h.state.listOutput = list([shared]);
    assert.deepEqual(await h.go(), { state: "read_failed" });
    assert.equal(h.state.created.length, 0);
    await assert.rejects(stat(h.workspaces));
  }
  const h = await host();
  h.state.listOutput = list([entry(A), entry(A)]);
  assert.deepEqual(await h.go(), { state: "read_failed" });
  h.state.listOutput = list([entry(A)], [{ directory: "@x", sources: [] }]);
  assert.deepEqual(await h.go(), { state: "read_failed" });
  assert.equal(h.state.created.length, 0);
});

test("a symlinked folder is refused", async () => {
  const h = await host();
  await mkdir(h.workspaces, { recursive: true });
  await mkdir(join(h.dir, "elsewhere"));
  await symlink(join(h.dir, "elsewhere"), join(h.workspaces, `@${A}`));
  h.state.listOutput = list([entry(A)]);
  await assert.rejects(h.go());
  assert.equal(h.state.created.length, 0);
});

test("the cap is 32 shared channels, and an owned workspace wins a conflict", async () => {
  const h = await host();
  const many = (n) => Array.from({ length: n }, (_, i) => entry(`00000000-0000-4000-8000-${String(i).padStart(12, "0")}`));
  h.state.listOutput = list(many(33));
  assert.deepEqual(await h.go(), { state: "read_failed" });
  assert.equal(h.state.created.length, 0);
  h.state.listOutput = list(many(32));
  assert.deepEqual(await h.go(), { state: "synced", shared: 32 });
  // The owned list cannot hold a '@' directory, so a conflicting list is invalid rather than shadowed.
  assert.equal(h.state.created.length, 32);
});

test("labels are cleaned of invisible characters and capped", () => {
  assert.equal(sharedLabel({ name: "A‮b​", directory: `@${A}` }), "Ab");
  assert.equal(sharedLabel({ name: " ", directory: `@${A}` }), null);
  assert.equal([...sharedLabel({ name: "x".repeat(100), directory: `@${A}` })].length, 64);
});

test("the reconciler does nothing without an enrolled identity and skips overlapping runs", async () => {
  const h = await host();
  h.state.listOutput = list([entry(A)]);
  let identity = null;
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  const tick = createSharedReconciler({ run: h.run, exec: h.exec, home: h.home, store: h.store, identity: async () => { await gate; return identity; } });
  const first = tick();
  assert.deepEqual(await tick(), { state: "skipped" });
  release();
  assert.deepEqual(await first, { state: "unchanged" });
  assert.equal(h.state.calls.length, 0);
  identity = KEY;
  assert.deepEqual(await tick(), { state: "synced", shared: 1 });
});

test("without a Paseo CLI the folders are made but nothing is registered or retired", async () => {
  const h = await host();
  h.state.cliMissing = true;
  h.state.listOutput = list([entry(A)]);
  assert.deepEqual(await h.go(), { state: "cli_missing" });
  assert.equal((await stat(join(h.workspaces, `@${A}`))).mode & 0o777, 0o700);
  assert.deepEqual(h.state.created, []);
  h.state.cliMissing = false;
  assert.deepEqual(await h.go(), { state: "synced", shared: 1 });
  assert.equal(h.state.created.length, 1);
});

test("the Paseo CLI is found from BUZZ_PASEO_BIN, PATH or an install folder, and probed again later", async () => {
  assert.deepEqual(paseoCandidates({ BUZZ_PASEO_BIN: "/x/paseo" }, "/h").slice(0, 3), ["/x/paseo", "paseo", "/h/.local/bin/paseo"]);
  let clock = 0;
  let candidates = ["/nonexistent/paseo"];
  const exec = createPaseoExec({ candidates: () => candidates, now: () => clock });
  assert.equal((await exec(["--version"])).code, CLI_MISSING);
  candidates = ["/bin/true"];
  assert.equal((await exec(["--version"])).code, CLI_MISSING, "no probe before the retry time");
  clock += 10 * 60_000;
  assert.equal((await exec(["project", "ls"])).code, 0, "found on the next probe");
});
