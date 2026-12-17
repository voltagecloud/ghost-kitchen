import assert from "node:assert/strict";
import { sync } from "./workspaces.mjs";

// A fake daemon that answers after two polls, one repository already
// checked out and registered, one cloneable, one the token cannot read, and
// the ~/buzz home of restored conversations.
const home = "/home/paseo";
const present = new Set([`${home}/code/voltagecloud/ghost-kitchen`]);
const calls = [];
let polls = 0;
const exec = async (command, args) => {
  calls.push([command, ...args]);
  if (command === "paseo" && args[0] === "project" && args[1] === "ls") {
    polls += 1;
    if (polls < 3) return { code: 1, stdout: "" };
    return { code: 0, stdout: JSON.stringify([{ path: "/" }, { path: `${home}/code/voltagecloud/ghost-kitchen` }]) };
  }
  if (command === "paseo-code" && args[0] === "clone") {
    if (args[1] === "voltagecloud/private") return { code: 1, stdout: "" };
    present.add(`${home}/code/${args[1]}`);
    return { code: 0, stdout: "" };
  }
  if (command === "paseo" && args[1] === "create") return { code: 0, stdout: "" };
  throw new Error(`unexpected ${command} ${args.join(" ")}`);
};
const logs = [];
const results = await sync({
  repos: ["voltagecloud/ghost-kitchen", "voltagecloud/example", "voltagecloud/private"], projects: [`${home}/buzz`],
  home, exec, log: (line) => logs.push(line), delayMs: 1, exists: (dir) => present.has(dir),
});
assert.deepEqual(results, [
  { project: `${home}/buzz`, state: "registered" },
  { repo: "voltagecloud/ghost-kitchen", state: "registered" },
  { repo: "voltagecloud/example", state: "registered" },
  { repo: "voltagecloud/private", state: "clone_failed" },
]);
// The existing checkout is neither cloned nor registered again. ~/buzz is
// registered before any clone, so the restore that waits for it does not
// wait for clones.
assert.ok(!calls.some((call) => call.join(" ") === "paseo-code clone voltagecloud/ghost-kitchen"));
assert.deepEqual(calls.filter((call) => call[2] === "create"), [
  ["paseo", "project", "create", `${home}/buzz`],
  ["paseo", "project", "create", `${home}/code/voltagecloud/example`],
]);
assert.ok(calls.findIndex((call) => call[2] === "create") < calls.findIndex((call) => call[0] === "paseo-code"), "~/buzz before clones");
assert.ok(logs.some((line) => line.includes("could not clone voltagecloud/private")));
assert.ok(!logs.join(" ").includes("github_pat"));

// Built-in folders can have the same basename as a checkout or a channel.
// Only the default project labels follow the daemon. Custom names stay put.
{
  const projects = [
    { projectId: "fallback", path: `${home}/buzz`, name: "buzz" },
    { projectId: "assistant", path: `${home}/assistant`, name: "assistant" },
    { projectId: "repo", path: `${home}/code/voltagecloud/buzz`, name: "buzz" },
    { projectId: "channel", path: `${home}/workspaces/assistant`, name: "assistant" },
  ];
  const renamed = [];
  const run = () => sync({ home, repos: [], projects: [`${home}/buzz`], exec: async (_, args) => {
    if (args[1] === "ls") return { code: 0, stdout: JSON.stringify(projects) };
    assert.deepEqual(args.slice(0, 4), ["project", "rename", "--json", "--"]);
    renamed.push(args.slice(4));
    projects.find((p) => p.projectId === args[4]).name = args[5];
    return { code: 0 };
  } });
  await run();
  projects[1].name = "My work";
  await run();
  assert.deepEqual(renamed, [["fallback", "Restored threads"], ["assistant", "Assistant sessions"]]);
}

// No configured repositories: nothing runs.
calls.length = 0;
assert.deepEqual(await sync({ repos: [], home, exec }), []);
assert.equal(calls.length, 0);

// A daemon that never answers stops after the bounded attempts.
const silent = async () => ({ code: 1, stdout: "" });
const gaveUp = await sync({ repos: ["voltagecloud/ghost-kitchen"], projects: [`${home}/buzz`], home, exec: silent, attempts: 3, delayMs: 1 });
assert.deepEqual(gaveUp, [{ project: `${home}/buzz`, state: "daemon_unavailable" }, { repo: "voltagecloud/ghost-kitchen", state: "daemon_unavailable" }]);

// Without repositories, ~/buzz is still registered, and only once.
calls.length = 0;
polls = 3;
assert.deepEqual(await sync({ repos: [], projects: [`${home}/buzz`], home, exec, delayMs: 1 }), [{ project: `${home}/buzz`, state: "registered" }]);
assert.equal(calls.filter((call) => call[2] === "create").length, 1);
console.log("workspaces: ok");

// Production routing roots with real directories, agent records, and shared
// clones. Only external CLI/daemon discovery and clone transport are replaced.
const { syncWorkspaces, createSync, liveCwds } = await import("./workspaces.mjs");
const { mkdtemp, mkdir, writeFile, readFile, readdir, lstat, rm } = await import("node:fs/promises");
const { spawnSync } = await import("node:child_process");
const os = await import("node:os");
const path = await import("node:path");
const tmp = await mkdtemp(path.join(os.tmpdir(), "paseo-workspaces-"));
const owner = "a".repeat(64);
const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const ws = (slug, sources = []) => ({ owner, slug, name: slug, channel, sources: sources.map((repo) => `https://github.com/${repo}`), directory: slug, created_at: 1 });
const exists = (file) => lstat(file).then(() => true, () => false);
const git = (dir, ...args) => {
  const result = spawnSync("git", ["-C", dir, ...args], { encoding: "utf8", env: { ...process.env, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" } });
  assert.equal(result.status, 0, result.stderr);
  return result.stdout;
};
try {
  const home = tmp;
  const paseoHome = path.join(home, ".paseo");
  await mkdir(path.join(home, "buzz"));
  await mkdir(path.join(paseoHome, "agents", "records"), { recursive: true });
  const record = (id, cwd, archivedAt) => writeFile(path.join(paseoHome, "agents", "records", `${id}.json`), JSON.stringify({ cwd, archivedAt, provider: "brokkr" }));
  let selected = [ws("scratch"), ws("review-a", ["fixture/shared"]), ws("review-b", ["fixture/shared"])];
  let manifest = ["fixture/prefetch"];
  let readFails = false;
  let convergeFails = false;
  let scopeOverride = null;
  let holdRead = null;
  const projects = new Set();
  const actions = [];
  const clone = async (repo) => {
    const dir = path.join(home, "code", repo);
    await mkdir(dir, { recursive: true });
    git(dir, "init", "-q");
    git(dir, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test", "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-qm", "initial");
    git(dir, "remote", "add", "origin", `https://github.com/${repo}.git`);
    git(dir, "update-ref", "refs/remotes/origin/main", "HEAD");
  };
  const execute = async (cmd, args) => {
    actions.push([cmd, ...args]);
    if (cmd === "buzz" && args[1] === "channel-members") {
      assert.deepEqual(args, ["paseo", "channel-members", "converge", "--owner", owner]);
      return { code: convergeFails ? 1 : 0, stdout: "" };
    }
    if (cmd === "buzz") {
      assert.deepEqual(args.slice(0, 5), ["paseo", "workspace", "list", "--owner", owner]);
      if (holdRead) await holdRead;
      return { code: readFails ? 1 : 0, stdout: JSON.stringify(selected) };
    }
    if (cmd === "paseo-code" && args[0] === "scope") return scopeOverride ?? { code: 0, stdout: JSON.stringify(manifest) };
    if (cmd === "paseo" && args[1] === "ls") return { code: 0, stdout: JSON.stringify([...projects].map((path) => ({ path }))) };
    if (cmd === "paseo" && args[1] === "create") { projects.add(args[2]); return { code: 0 }; }
    if (cmd === "paseo-code" && args[0] === "clone") { await clone(args[1]); return { code: 0 }; }
    // The daemon runs no Git commands; a clone inspection or removal fails here.
    throw new Error(`unexpected ${cmd} ${args}`);
  };
  const options = { owner, home, paseoHome, exec: execute, delayMs: 0, attempts: 1 };
  const tick = createSync(options);
  assert.equal((await tick()).state, "synced");
  // Every tick first retries the pending channel member changes the invite log holds.
  assert.ok(actions.some(([cmd, ...args]) => cmd === "buzz" && args[1] === "channel-members" && args[2] === "converge"));
  assert.equal(actions.findIndex(([, ...args]) => args[1] === "channel-members"), 0, "before the workspace read");
  convergeFails = true;
  assert.equal((await tick()).state, "synced", "a failed convergence never holds back the sync");
  convergeFails = false;
  const root = path.join(home, "workspaces");
  for (const slug of ["scratch", "review-a", "review-b"]) {
    assert.ok(projects.has(path.join(root, slug)));
    assert.deepEqual(await readdir(path.join(root, slug)), [], "routing root stays empty, even with sources");
  }
  assert.equal(await exists(path.join(home, "code", "fixture", "shared")), false, "workspace sources cause no background clones");
  assert.ok(!actions.some(([cmd]) => cmd === "git"));
  assert.equal(await exists(path.join(paseoHome, "buzz-workspaces-prompt.txt")), false);

  // Existing manifest prefetch still clones and registers only its entries.
  assert.deepEqual(actions.filter(([cmd, arg]) => cmd === "paseo-code" && arg === "clone"), [["paseo-code", "clone", "fixture/prefetch"]]);
  assert.ok(projects.has(path.join(home, "code", "fixture", "prefetch")));
  await rm(path.join(home, "code", "fixture", "prefetch"), { recursive: true });
  actions.length = 0;
  await tick();
  assert.ok(!actions.some(([cmd, arg]) => cmd === "paseo-code" && arg === "clone"), "manifest prefetch stays one-time, as on main");
  await syncWorkspaces(options); // A new startup still performs manifest prefetch.
  // A source cloned on demand is reused without creating source views.
  await clone("fixture/shared");
  await tick();
  assert.ok(await exists(path.join(home, "code", "fixture", "shared")));
  assert.deepEqual(await readdir(path.join(root, "review-a")), []);

  // Removal retains directory and registration across resyncs.
  selected = [ws("scratch")];
  await tick(); await tick();
  assert.ok(await exists(path.join(root, "review-a")));
  assert.ok(projects.has(path.join(root, "review-a")));

  // Accept 32 active workspaces. Oversized CLI output changes nothing.
  selected = Array.from({ length: 32 }, (_, i) => ws(`active-${i}`));
  assert.equal((await tick()).workspaces, 32);
  const stateFile = path.join(paseoHome, "buzz-workspaces.json");
  const snapshot = await readFile(stateFile, "utf8");
  const entries = await readdir(root);
  selected.push(ws("overflow"));
  assert.equal((await tick()).state, "read_failed");
  assert.deepEqual(await readdir(root), entries);
  assert.equal(await readFile(stateFile, "utf8"), snapshot);

  // Forty live retired roots survive cleanup, independently of the cap of 32
  // unused retired routing directories. Forty clone cwds are live too.
  for (let i = 0; i < 40; i++) {
    await mkdir(path.join(root, `live-${i}`));
    await clone(`fixture/live-${i}`);
    await record(`root-${i}`, path.join(root, `live-${i}`));
    await record(`code-${i}`, `~/code/fixture/live-${i}`);
  }
  selected = [];
  await tick(); await tick();
  for (let i = 0; i < 40; i++) {
    assert.ok(await exists(path.join(root, `live-${i}`)), `live directory ${i}`);
    assert.ok(await exists(path.join(home, "code", "fixture", `live-${i}`)), `live clone ${i}`);
  }
  assert.equal((await readdir(root)).length, 40 + 32);

  // On-demand clones are first-class: shared clones last until pod
  // replacement, so the daemon removes none, even unused ones.
  for (const name of ["direct", "unused"]) await clone(`fixture/${name}`);
  await record("direct", "~/code/fixture/direct");
  await tick();
  assert.ok(await exists(path.join(home, "code", "fixture", "unused")), "unused clone remains");

  // Incomplete records disable cleanup. Archiving releases the retired-root
  // pin; the archived agent's clone still remains.
  await writeFile(path.join(paseoHome, "agents", "records", "bad.json"), "{");
  await mkdir(path.join(root, "extra"));
  await tick();
  assert.ok(await exists(path.join(root, "extra")));
  await rm(path.join(paseoHome, "agents", "records", "bad.json"));
  await record("direct", "~/code/fixture/direct", new Date().toISOString());
  await record("root-0", path.join(root, "live-0"), new Date().toISOString());
  const retirement = JSON.parse(await readFile(stateFile, "utf8"));
  retirement.retired["live-0"].retiredAt = 0;
  await writeFile(stateFile, JSON.stringify(retirement));
  await tick();
  assert.ok(await exists(path.join(home, "code", "fixture", "direct")), "archiving removes no clone");
  assert.equal(await exists(path.join(root, "live-0")), false);

  // Failed reads change no registration, directories or state.
  actions.length = 0;
  const beforeFailure = await readFile(stateFile, "utf8");
  const rootsBeforeFailure = await readdir(root);
  readFails = true;
  assert.equal((await tick()).state, "read_failed");
  const workspaceReads = actions.filter(([, ...args]) => args[1] !== "channel-members");
  assert.equal(workspaceReads.length, 2, "the flag call and the older-CLI fallback; nothing else");
  assert.ok(actions.every(([cmd]) => cmd === "buzz"));
  assert.equal(await readFile(stateFile, "utf8"), beforeFailure);
  assert.deepEqual(await readdir(root), rootsBeforeFailure);
  readFails = false;
  for (const failure of [{ code: 1, stdout: "[]" }, { code: 0, stdout: "{" }]) {
    actions.length = 0;
    scopeOverride = failure;
    assert.equal((await tick()).state, "read_failed");
    assert.equal(actions.filter(([, ...args]) => args[1] !== "channel-members").length, 2, "failed manifest starts no filesystem or daemon operations");
    assert.equal(await readFile(stateFile, "utf8"), beforeFailure);
    assert.deepEqual(await readdir(root), rootsBeforeFailure);
  }
  scopeOverride = null;
  let release;
  holdRead = new Promise((resolve) => { release = resolve; });
  const pending = tick();
  assert.deepEqual(await tick(), { state: "skipped" });
  release(); holdRead = null;
  assert.equal((await pending).state, "synced");
  assert.ok((await liveCwds(paseoHome, home)).length >= 40);
} finally { await rm(tmp, { recursive: true, force: true }); }
console.log("owner workspaces: ok");

// Paseo labels from workspace names, against a fake project registry with
// Paseo 0.19.1's rename semantics: a trimmed custom name over the directory
// name, `--reset` clears it, and the CLI needs `--` before the id and name.
{
  const { workspaceLabel } = await import("./workspaces.mjs");
  const tmp = await mkdtemp(path.join(os.tmpdir(), "paseo-labels-"));
  try {
    const home = tmp;
    const paseoHome = path.join(home, ".paseo");
    await mkdir(path.join(home, "buzz"));
    await mkdir(path.join(paseoHome, "agents", "records"), { recursive: true });
    const root = path.join(home, "workspaces");
    const stateFile = path.join(paseoHome, "buzz-workspaces.json");
    const legacy = `buzz-${channel}`;
    const named = (slug, name) => ({ ...ws(slug), name });
    const registry = new Map();
    let nextId = 1;
    let clock = 1_000_000;
    let selected = [named(legacy, "Payments Review"), named("ops", "Ops"), ws("plain")];
    const renames = [];
    let failRenames = 0;
    let landsAnyway = false;
    let crash = false;
    let labelReadFails = false;
    let labelReadDies = false;
    const labelTimeouts = [];
    const logs = [];
    const execute = async (cmd, args, timeout) => {
      if (cmd === "buzz" && args[1] === "channel-members") return { code: 0, stdout: "" };
      if (cmd === "buzz") return { code: 0, stdout: JSON.stringify(selected) };
      if (cmd === "paseo-code" && args[0] === "scope") return { code: 0, stdout: "[]" };
      assert.equal(`${cmd} ${args[0]}`, "paseo project");
      if (args[1] === "ls") {
        // Registration lists without a timeout; the label read passes its own.
        if (timeout !== undefined) labelTimeouts.push(timeout);
        if (timeout !== undefined && labelReadFails) return { code: -1, stdout: "" };
        if (timeout !== undefined && labelReadDies) throw new Error("the daemon process died during the label read");
        return { code: 0, stdout: JSON.stringify([...registry].map(([dir, p]) => ({ projectId: p.projectId, name: p.customName ?? path.basename(dir), kind: "non_git", path: dir }))) };
      }
      if (args[1] === "create") {
        if (!registry.has(args[2])) registry.set(args[2], { projectId: `prj_${nextId++}`, customName: null });
        return { code: 0, stdout: "" };
      }
      assert.equal(args[1], "rename");
      assert.equal(args[2], "--json");
      labelTimeouts.push(timeout);
      renames.push(args.slice(3));
      const reset = args.at(-1) === "--reset";
      if (!reset) assert.equal(args[3], "--", "a label may start with a dash");
      const [id, name] = reset ? [args[3], null] : [args[4], args[5]];
      const project = [...registry.values()].find((p) => p.projectId === id);
      const apply = () => { project.customName = name?.trim() || null; };
      if (crash) { apply(); throw new Error("the daemon process died after Paseo applied the label"); }
      if (failRenames > 0) {
        failRenames -= 1;
        if (landsAnyway) apply();
        return { code: landsAnyway ? -1 : 1, stdout: "" };
      }
      if (!project) return { code: 1, stdout: "" };
      apply();
      return { code: 0, stdout: "{}" };
    };
    const shown = (slug) => { const p = registry.get(path.join(root, slug)); return p.customName ?? slug; };
    const labels = async () => JSON.parse(await readFile(stateFile, "utf8")).labels;
    const options = { owner, home, paseoHome, exec: execute, log: (line) => logs.push(line), delayMs: 0, attempts: 1, now: () => clock };
    // A label set by hand in Paseo before this rollout.
    await mkdir(path.join(root, "ops"), { recursive: true });
    registry.set(path.join(root, "ops"), { projectId: "prj_hand", customName: "My ops" });

    // First sync: an existing buzz-<uuid> workspace gets its name; a hand label and a nameless workspace stay.
    let tick = createSync(options);
    assert.equal((await tick()).state, "synced");
    assert.equal(shown(legacy), "Payments Review");
    assert.equal(shown("ops"), "My ops");
    assert.equal(shown("plain"), "plain");
    assert.deepEqual(renames, [["--", registry.get(path.join(root, legacy)).projectId, "Payments Review"]]);
    assert.deepEqual((await labels())[legacy], { projectId: registry.get(path.join(root, legacy)).projectId, label: "Payments Review" });
    assert.deepEqual((await labels()).ops, { projectId: "prj_hand", manual: true });
    assert.ok(logs.some((line) => line === "the Paseo label of ops was set by hand; the daemon leaves it"));
    assert.ok(!logs.join("\n").includes("Payments Review"), "logs name directories, never workspace names");

    // A rename in Buzz updates the label; the hand label still stays.
    renames.length = 0;
    selected = [named(legacy, "Payments"), named("ops", "Operations"), ws("plain")];
    await tick();
    assert.equal(shown(legacy), "Payments");
    assert.equal(shown("ops"), "My ops");
    assert.deepEqual(renames, [["--", registry.get(path.join(home, "buzz")).projectId, "Restored threads"], ["--", registry.get(path.join(root, legacy)).projectId, "Payments"]]);

    // Restart: a new process with the same home changes nothing.
    renames.length = 0;
    tick = createSync(options);
    await tick(); await tick();
    assert.deepEqual(renames, []);
    assert.equal(shown(legacy), "Payments");

    // An edit by hand in Paseo after the daemon labelled it: left alone, now and after later Buzz renames.
    registry.get(path.join(root, legacy)).customName = "Mine";
    await tick();
    selected = [named(legacy, "Payments 2"), named("ops", "Operations"), ws("plain")];
    await tick();
    tick = createSync(options);
    await tick();
    assert.deepEqual(renames, []);
    assert.equal(shown(legacy), "Mine");
    assert.deepEqual((await labels())[legacy], { projectId: registry.get(path.join(root, legacy)).projectId, manual: true });
    // Clearing it in Paseo is an edit by hand too.
    registry.get(path.join(root, legacy)).customName = null;
    await tick();
    assert.deepEqual(renames, []);

    // A failed write is logged, backs off and is retried; the sync itself completes.
    selected = [...selected, named("retry", "First"), named("later", "Second")];
    failRenames = 1;
    logs.length = 0;
    assert.equal((await tick()).state, "synced");
    assert.equal(shown("later"), "later", "one failing call per tick; the rest wait");
    assert.equal(shown("retry"), "retry");
    assert.ok(logs.includes("could not set the Paseo label of later; retrying in 60 s"));
    assert.deepEqual((await labels()).later, { projectId: registry.get(path.join(root, "later")).projectId, label: "later", pending: "Second", failures: 1, retryAt: clock + 60_000 });
    renames.length = 0;
    clock += 30_000;
    await tick();
    assert.equal(shown("retry"), "First", "healthy labels go first");
    assert.deepEqual(renames.map((call) => call.at(-1)), ["First"], "not before its retry time");
    clock += 30_000;
    failRenames = 1;
    await tick();
    assert.ok(logs.includes("could not set the Paseo label of later; retrying in 120 s"), "backoff doubles");
    clock += 120_000;
    await tick();
    assert.equal(shown("later"), "Second");
    assert.deepEqual((await labels()).later, { projectId: registry.get(path.join(root, "later")).projectId, label: "Second" });

    // A write that lands although its reply is lost is not taken for a hand edit, even after a restart.
    selected = selected.map((w) => (w.slug === "retry" ? named("retry", "Renamed") : w));
    failRenames = 1; landsAnyway = true;
    await tick();
    landsAnyway = false;
    assert.equal(shown("retry"), "Renamed");
    assert.equal((await labels()).retry.pending, "Renamed");
    renames.length = 0;
    tick = createSync(options);
    await tick();
    assert.deepEqual(renames, []);
    assert.deepEqual((await labels()).retry, { projectId: registry.get(path.join(root, "retry")).projectId, label: "Renamed" });
    // The same, when the workspace is renamed again before the next tick: still the daemon's label.
    selected = selected.map((w) => (w.slug === "retry" ? named("retry", "Renamed 2") : w));
    failRenames = 1; landsAnyway = true;
    await tick();
    landsAnyway = false;
    selected = selected.map((w) => (w.slug === "retry" ? named("retry", "Renamed 3") : w));
    await tick();
    assert.equal(shown("retry"), "Renamed 3");
    assert.deepEqual((await labels()).retry, { projectId: registry.get(path.join(root, "retry")).projectId, label: "Renamed 3" });

    // A crash right after Paseo applies a label: the label saved as pending beforehand is recognised.
    selected = selected.map((w) => (w.slug === "retry" ? named("retry", "Crashed") : w));
    crash = true;
    await assert.rejects(tick());
    crash = false;
    assert.equal(shown("retry"), "Crashed");
    renames.length = 0;
    tick = createSync(options);
    await tick();
    assert.deepEqual(renames, []);
    assert.deepEqual((await labels()).retry, { projectId: registry.get(path.join(root, "retry")).projectId, label: "Crashed" });

    // A name that becomes the slug, or loses every visible character, returns to Paseo's default.
    selected = selected.map((w) => (w.slug === "retry" ? named("retry", "retry") : w.slug === "later" ? named("later", "\u200B\u202E") : w));
    await tick();
    assert.equal(registry.get(path.join(root, "retry")).customName, null);
    assert.equal(registry.get(path.join(root, "later")).customName, null);
    assert.deepEqual(renames.slice(-2).map((call) => call.at(-1)), ["--reset", "--reset"]);

    // A project that Paseo re-creates under a new id starts again from its default.
    registry.set(path.join(root, legacy), { projectId: "prj_new", customName: null });
    await tick();
    assert.equal(shown(legacy), "Payments 2");

    // A deleted workspace keeps its label while its directory remains; its entry goes with the directory.
    selected = selected.filter((w) => w.slug !== legacy);
    renames.length = 0;
    await tick();
    assert.deepEqual(renames, []);
    assert.equal(shown(legacy), "Payments 2");
    assert.deepEqual((await labels())[legacy], { projectId: "prj_new", label: "Payments 2" });
    const retired = JSON.parse(await readFile(stateFile, "utf8"));
    retired.retired[legacy].retiredAt = 0;
    await writeFile(stateFile, JSON.stringify(retired));
    for (let i = 0; i < 32; i++) await mkdir(path.join(root, `old-${i}`));
    await tick();
    assert.equal(await exists(path.join(root, legacy)), false);
    assert.equal((await labels())[legacy], undefined);

    // A lost state file only releases labels; it never overwrites one.
    await writeFile(stateFile, "{}");
    renames.length = 0;
    selected = selected.map((w) => (w.slug === "ops" ? named("ops", "Ops again") : w.slug === "retry" ? named("retry", "Back") : w));
    registry.get(path.join(root, "later")).customName = "Second";
    await tick();
    assert.equal(shown("later"), "Second");
    assert.equal(shown("ops"), "My ops");
    assert.equal(shown("retry"), "Back", "a default label is still the daemon's");

    // A Paseo name that already equals the workspace's label is in sync, even
    // when it was set by hand: the daemon manages it again.
    selected = selected.map((w) => (w.slug === "ops" ? named("ops", "My ops") : w));
    logs.length = 0;
    await tick();
    assert.deepEqual((await labels()).ops, { projectId: "prj_hand", label: "My ops" });
    assert.ok(logs.includes("the Paseo label of ops matches its workspace name; the daemon manages it again"));
    selected = selected.map((w) => (w.slug === "ops" ? named("ops", "Ops 3") : w));
    await tick();
    assert.equal(shown("ops"), "Ops 3");

    // A failing label read leaves labels untouched and still saves the new workspace.
    const labelsBefore = await labels();
    selected = [...selected, named("fresh", "Fresh")];
    labelReadFails = true; logs.length = 0; renames.length = 0;
    assert.equal((await tick()).state, "synced");
    labelReadFails = false;
    assert.ok(await exists(path.join(root, "fresh")));
    assert.deepEqual(await labels(), labelsBefore);
    assert.deepEqual(renames, []);
    assert.ok(logs.includes("could not read Paseo projects; labels retry on the next tick"));
    await tick();
    assert.equal(shown("fresh"), "Fresh");
    // Even a process that dies during the label read has already written the state.
    selected = [...selected, named("late", "Late")];
    labelReadDies = true;
    await assert.rejects(tick());
    labelReadDies = false;
    assert.ok(JSON.parse(await readFile(stateFile, "utf8")).directories.includes("late"));

    // Every label read and write is bounded; with no workspaces, Paseo is not asked at all.
    assert.ok(labelTimeouts.length > 10 && labelTimeouts.every((ms) => ms === 30_000), String(labelTimeouts));
    selected = []; labelTimeouts.length = 0;
    await tick();
    assert.deepEqual(labelTimeouts, []);

    // Labels are cleaned like speakers::name, by the cases its Rust test and Ghost Kitchen Setup's test share.
    const label = (name, slug = "x") => workspaceLabel({ slug, name, directory: slug });
    const rules = JSON.parse(await readFile(new URL("../../../test-fixtures/paseo-label-rules.json", import.meta.url), "utf8"));
    for (const { name, label: expected } of rules.cases) assert.equal(label(name) ?? "", expected, JSON.stringify(name));
    assert.equal(label("x", "x"), null, "a record without a name reports its slug");
    assert.equal(label("\u200B", "y"), null);
    assert.equal(workspaceLabel({ slug: "Mixed Slug", name: "mixed", directory: "mixed" }), null, "the directory is Paseo's default");
    assert.equal(workspaceLabel({ slug: "Mixed Slug", name: "Mixed Slug", directory: "_0123456789abcdef" }), null, "a nameless record with a hashed directory keeps it");
  } finally { await rm(tmp, { recursive: true, force: true }); }
  console.log("workspace labels: ok");
}

// Shared channels: `workspace list --with-shared` adds `$HOME/workspaces/@<uuid>` projects.
{
  const { stat } = await import("node:fs/promises");
  const tmp = await mkdtemp(path.join(os.tmpdir(), "paseo-shared-"));
  try {
    const home = tmp;
    const paseoHome = path.join(home, ".paseo");
    const root = path.join(home, "workspaces");
    const stateFile = path.join(paseoHome, "buzz-workspaces.json");
    await mkdir(path.join(home, "buzz"));
    await mkdir(path.join(paseoHome, "agents", "records"), { recursive: true });
    const uuid = (n) => `8b0e0000-0000-4000-8000-${String(n).padStart(12, "0")}`;
    const share = (n, name = `chan-${n}`) => ({ channel: uuid(n), name, directory: `@${uuid(n)}`, can_post: true });
    let owned = [ws("mine")];
    let shared = [share(1, "engineering")];
    let mode = "new"; // new | fail | old
    const flags = [];
    const registry = new Map();
    const renames = [];
    const execute = async (cmd, args) => {
      if (cmd === "buzz" && args[1] === "channel-members") return { code: 0, stdout: "{}" };
      if (cmd === "buzz") {
        flags.push(args.includes("--with-shared"));
        if (mode === "fail") return { code: 1, stdout: "" };
        if (mode === "old") return args.includes("--with-shared") ? { code: 2, stdout: "" } : { code: 0, stdout: JSON.stringify(owned) };
        return { code: 0, stdout: JSON.stringify({ workspaces: owned, shared }) };
      }
      if (cmd === "paseo-code") return { code: 0, stdout: "[]" };
      if (args[1] === "ls") return { code: 0, stdout: JSON.stringify([...registry].map(([dir, p]) => ({ projectId: p.projectId, name: p.name ?? path.basename(dir), path: dir }))) };
      if (args[1] === "create") { if (!registry.has(args[2])) registry.set(args[2], { projectId: `prj_${registry.size}`, name: null }); return { code: 0 }; }
      assert.equal(args[1], "rename");
      renames.push(args.slice(3));
      for (const [, p] of registry) if (p.projectId === args[4]) p.name = args[5];
      return { code: 0 };
    };
    const tick = createSync({ owner, home, paseoHome, exec: execute, delayMs: 0, attempts: 1 });
    const dir = (n) => path.join(root, `@${uuid(n)}`);
    const state = async () => readFile(stateFile, "utf8");

    // Created with 0700, registered and labelled with the relay channel name.
    assert.deepEqual(await tick(), { state: "synced", workspaces: 1, shared: 1 });
    assert.equal(flags[0], true);
    assert.equal((await stat(dir(1))).mode & 0o777, 0o700);
    assert.ok(registry.has(dir(1)));
    assert.equal(registry.get(dir(1)).name, "engineering");
    assert.equal(registry.get(path.join(root, "mine")).name, null);

    // A failed list changes nothing; user files survive.
    await writeFile(path.join(dir(1), "notes.txt"), "keep");
    const before = await state();
    mode = "fail";
    assert.equal((await tick()).state, "read_failed");
    assert.equal(await state(), before);
    assert.ok(await exists(dir(1)));

    // An old CLI rejects the flag: owned-only fallback, shared state untouched.
    mode = "old"; flags.length = 0;
    assert.deepEqual(await tick(), { state: "synced", workspaces: 1, shared: 0 });
    assert.deepEqual(flags, [true, false]);
    assert.ok(JSON.parse(await state()).directories.includes(`@${uuid(1)}`), "shared stays active under an old CLI");
    assert.deepEqual(JSON.parse(await state()).retired, {});
    assert.equal(registry.get(dir(1)).name, "engineering");

    // A confirmed leave retires the project from the active set and keeps its files.
    mode = "new"; shared = [share(2)];
    await tick();
    let saved = JSON.parse(await state());
    assert.ok(!saved.directories.includes(`@${uuid(1)}`) && saved.directories.includes(`@${uuid(2)}`));
    assert.ok(saved.retired[`@${uuid(1)}`]);
    assert.equal(await readFile(path.join(dir(1), "notes.txt"), "utf8"), "keep");
    assert.ok(await exists(dir(2)));

    // An empty retired folder goes only once past the retention cap; no user file is ever removed.
    assert.equal(await exists(dir(1)), true);

    // Owned workspaces win on conflict.
    owned = [ws("mine")]; shared = [{ ...share(3), directory: "@" + uuid(3) }];
    assert.equal((await tick()).shared, 1);

    // Malicious or malformed directory values reject the whole list and change nothing.
    const kept = await state();
    const evil = [
      { ...share(4), directory: "@../../etc" },
      { ...share(4), directory: "@" + uuid(4) + "/.." },
      { ...share(4), directory: uuid(4) },
      { ...share(4), channel: uuid(4).toUpperCase(), directory: "@" + uuid(4).toUpperCase() },
      { ...share(4), channel: "../x", directory: "@../x" },
      { ...share(4), directory: "@" + uuid(5) },
      { ...share(4), name: 7 },
    ];
    for (const entry of evil) {
      shared = [entry];
      assert.equal((await tick()).state, "read_failed", JSON.stringify(entry));
    }
    owned = [{ ...ws("x"), directory: "@" + uuid(6) }]; shared = [];
    assert.equal((await tick()).state, "read_failed", "owned directories cannot start with @");
    assert.equal(await state(), kept);
    assert.deepEqual((await readdir(root)).filter((name) => name.includes("..")), []);

    // At most 32 shared channels.
    owned = [ws("mine")];
    shared = Array.from({ length: 32 }, (_, i) => share(100 + i));
    assert.equal((await tick()).shared, 32);
    shared.push(share(200));
    assert.equal((await tick()).state, "read_failed");
    assert.equal(await exists(dir(200)), false);
  } finally { await rm(tmp, { recursive: true, force: true }); }
  console.log("shared workspaces: ok");
}
