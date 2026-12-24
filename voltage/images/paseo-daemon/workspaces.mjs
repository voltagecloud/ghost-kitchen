#!/usr/bin/env node
// Register empty routing roots for the Rust CLI's owner workspaces. Never interpret relay
// events here: the CLI owns signatures, channel policy, ordering, caps and names.
import { childEnvironment } from "./github-child.mjs";
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { chmod, lstat, mkdir, readFile, readdir, realpath, rename, rmdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const MAX_SHARED = 32;
const CHANNEL_UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const RUN_TIMEOUT_MS = 5 * 60_000;
const CONVERGE_TIMEOUT_MS = 2 * 60_000;
const MAX_OUTPUT = 1024 * 1024;
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Capture bounded output and kill the entire helper process group at exit. */
export function run(command, args, timeoutMs = RUN_TIMEOUT_MS) {
  return new Promise((resolve) => {
    const child = spawn(command, args, { env: childEnvironment(command, args, process.env), detached: true, stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "", bytes = 0, failed = false;
    const kill = () => { try { process.kill(-child.pid, "SIGKILL"); } catch { /* Already gone. */ } };
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      bytes += Buffer.byteLength(chunk);
      if (bytes > MAX_OUTPUT) { failed = true; kill(); } else stdout += chunk;
    });
    child.stderr.resume();
    const timer = setTimeout(() => { failed = true; kill(); }, timeoutMs);
    child.on("error", () => { clearTimeout(timer); resolve({ code: -1, stdout: "" }); });
    child.on("close", (code) => { clearTimeout(timer); kill(); resolve({ code: failed ? -1 : code, stdout }); });
  });
}

/** Register directories before cloning manifest repositories (legacy projects). */
export async function sync({ repos, projects: directories = [], home, exec = run, log = () => {}, attempts = 60, delayMs = 2000, exists = existsSync }) {
  if (repos.length === 0 && directories.length === 0) return [];
  let projects = null;
  for (let attempt = 0; attempt < attempts && projects === null; attempt++) {
    const listed = await exec("paseo", ["project", "ls", "--json"]);
    if (listed.code === 0) {
      try { const parsed = JSON.parse(listed.stdout); if (Array.isArray(parsed)) projects = parsed; } catch { /* Retry readiness. */ }
    }
    if (projects === null) await sleep(delayMs);
  }
  if (projects === null) {
    log("the daemon did not answer; projects were not registered");
    return [...directories.map((project) => ({ project, state: "daemon_unavailable" })), ...repos.map((repo) => ({ repo, state: "daemon_unavailable" }))];
  }
  const registered = new Set(projects.map((project) => path.resolve(String(project.path ?? ""))));
  const register = async (directory) => {
    if (registered.has(path.resolve(directory))) return "registered";
    if ((await exec("paseo", ["project", "create", directory])).code !== 0) return "register_failed";
    registered.add(path.resolve(directory));
    return "registered";
  };
  const results = [];
  for (const project of directories) results.push({ project, state: await register(project) });
  // These local projects sit beside channels and checkouts in the sidebar.
  // Match only their default names and exact paths. Never move a session.
  if (directories.includes(path.join(home, "buzz"))) {
    for (const [folder, label] of [["buzz", "Restored threads"], ["assistant", "Assistant sessions"]]) {
      const project = projects.find((p) => p.path === path.join(home, folder) && p.name === folder);
      if (typeof project?.projectId !== "string") continue;
      const result = await exec("paseo", ["project", "rename", "--json", "--", project.projectId, label], LABEL_TIMEOUT_MS);
      if (result.code !== 0) log(`could not label the ${folder} project; retrying on the next sync`);
    }
  }
  for (const repo of repos) {
    const directory = path.join(home, "code", repo);
    if (!exists(directory)) {
      const cloned = await exec("paseo-code", ["clone", repo]);
      if (cloned.code !== 0 || !exists(directory)) {
        log(`could not clone ${repo}; check the GitHub read token permissions`);
        results.push({ repo, state: "clone_failed" });
        continue;
      }
    }
    results.push({ repo, state: await register(directory) });
  }
  return results;
}

const inside = (root, target) => target === root || target.startsWith(`${root}${path.sep}`);
async function directory(target) {
  await mkdir(target, { recursive: true, mode: 0o700 });
  if (await realpath(target) !== target || !(await lstat(target)).isDirectory()) throw new Error("managed directory must not be a symlink");
  // A shared folder is private to this user even if it existed before.
  if (path.basename(target).startsWith("@")) await chmod(target, 0o700);
}
const atomic = async (file, text) => {
  await writeFile(`${file}.tmp`, text, { mode: 0o600 });
  await rename(`${file}.tmp`, file);
};

/** Exhaustive live cwd snapshot. An unreadable/oversized record disables cleanup. */
export async function liveCwds(paseoHome, home) {
  const found = [];
  let count = 0;
  const scan = async (dir, depth) => {
    let entries;
    try { entries = await readdir(dir, { withFileTypes: true }); }
    catch (error) { if (depth === 0 && error.code === "ENOENT") return; throw error; }
    for (const entry of entries) {
      if (++count > 10_000) throw new Error("agent record scan exceeded its bound");
      const file = path.join(dir, entry.name);
      if (entry.isDirectory() && depth === 0) await scan(file, 1);
      else if (entry.name.endsWith(".json")) {
        const info = await lstat(file);
        if (!info.isFile() || info.size > MAX_OUTPUT) throw new Error("unreadable agent record");
        const record = JSON.parse(await readFile(file, "utf8"));
        if (record.archivedAt) continue;
        if (typeof record.cwd !== "string" || !record.cwd) throw new Error("live agent has no cwd");
        const cwd = record.cwd.startsWith("~/") ? path.join(home, record.cwd.slice(2)) : record.cwd;
        if (!path.isAbsolute(cwd)) throw new Error("live agent cwd is not absolute");
        found.push(path.resolve(cwd));
        try { found.push(await realpath(cwd)); } catch { /* Lexical path still pins a missing cwd. */ }
      } else if (entry.isDirectory() || entry.isSymbolicLink()) throw new Error("unknown agent record layout");
    }
  };
  await scan(path.join(paseoHome, "agents"), 0);
  return found;
}

/** Register routing roots and refresh source context. A failed read changes nothing. */
export async function syncWorkspaces({ owner, home, paseoHome = path.join(home, ".paseo"), exec = run, log = () => {}, attempts = 60, delayMs = 2000, prefetch = true, now = Date.now }) {
  // Retry the gateway changes a People removal or invite left pending, so a
  // transient failure does not leave a gateway in the channel until someone
  // reopens the panel. Bounded by one call and a timeout per tick; its
  // failure never holds back the workspace sync.
  if (owner) {
    const converged = await exec("buzz", ["paseo", "channel-members", "converge", "--owner", owner], CONVERGE_TIMEOUT_MS);
    if (converged.code !== 0) log("pending channel member changes did not converge; retrying on the next tick");
  }
  let workspaces, repos, shared = [], sharedKnown = false;
  try {
    let listed = { code: 0, stdout: "[]" };
    if (owner) {
      const base = ["paseo", "workspace", "list", "--owner", owner];
      listed = await exec("buzz", [...base, "--with-shared"]);
      // An older CLI rejects the flag: fall back to the owned-only array and touch no shared state.
      if (listed.code !== 0) listed = await exec("buzz", base);
    }
    if (listed.code !== 0) throw new Error("workspace list failed");
    const parsed = JSON.parse(listed.stdout);
    if (Array.isArray(parsed)) workspaces = parsed;
    else if (parsed && typeof parsed === "object" && Array.isArray(parsed.workspaces) && Array.isArray(parsed.shared)) {
      workspaces = parsed.workspaces;
      shared = parsed.shared;
      sharedKnown = true;
    } else throw new Error("invalid workspace list output");
    // Transport sanity only; selection, caps and slug mapping belong to Rust.
    if (workspaces.length > 32 || shared.length > MAX_SHARED) throw new Error("invalid workspace list output");
    for (const ws of workspaces) {
      if (typeof ws.directory !== "string" || !ws.directory || ws.directory === "." || ws.directory === ".." || path.basename(ws.directory) !== ws.directory ||
          ws.directory.startsWith("@") || !Array.isArray(ws.sources)) throw new Error("invalid workspace list output");
    }
    // A shared directory is '@' + a canonical lowercase UUID, so it cannot traverse or collide with an owned one.
    const seen = new Set();
    for (const entry of shared) {
      if (!entry || typeof entry.channel !== "string" || !CHANNEL_UUID.test(entry.channel) || entry.directory !== `@${entry.channel}` ||
          typeof entry.name !== "string" || typeof entry.can_post !== "boolean" || seen.has(entry.directory)) throw new Error("invalid workspace list output");
      seen.add(entry.directory);
    }
    // Owned workspaces win on conflict.
    const owned = new Set(workspaces.map((ws) => ws.directory));
    shared = shared.filter((entry) => !owned.has(entry.directory));
    const scope = await exec("paseo-code", ["scope"]);
    if (scope.code !== 0) throw new Error("repository manifest read failed");
    repos = JSON.parse(scope.stdout);
    if (!Array.isArray(repos)) throw new Error("invalid repository manifest");
  } catch {
    log("workspace or manifest read failed; kept all previous state");
    return { state: "read_failed" };
  }
  home = await realpath(home);
  const root = path.join(home, "workspaces");
  await directory(root);
  await directory(paseoHome);
  const stateFile = path.join(paseoHome, "buzz-workspaces.json");
  let previous = {};
  try { previous = JSON.parse(await readFile(stateFile, "utf8")); } catch (error) { if (error.code !== "ENOENT") throw error; }
  // Shared channels are projects too, labelled with the relay channel name like owned workspaces.
  const sharedWorkspaces = shared.map((entry) => ({ name: entry.name, directory: entry.directory }));
  const all = [...workspaces, ...sharedWorkspaces];
  const active = new Set(all.map((ws) => ws.directory));
  // An older CLI reports no shared channels: shared state stays exactly as it was.
  if (!sharedKnown && Array.isArray(previous.directories)) for (const dir of previous.directories) if (typeof dir === "string" && dir.startsWith("@")) active.add(dir);
  for (const ws of all) await directory(path.join(root, ws.directory));
  const results = await sync({ repos: [], projects: [path.join(home, "buzz"), ...all.map((ws) => path.join(root, ws.directory))], home, exec, log, attempts, delayMs });
  if (results.some((result) => result.state !== "registered")) return { state: "register_failed" };
  // Workspace sources are prompt context, never clone or worktree requests.
  let live = null;
  try { live = await liveCwds(paseoHome, home); } catch { log("agent records incomplete; skipped all cleanup"); }
  const retained = {};
  const unused = [];
  for (const entry of await readdir(root, { withFileTypes: true })) {
    if (!entry.isDirectory() || active.has(entry.name)) continue;
    const dir = path.join(root, entry.name);
    const retiredAt = previous.retired?.[entry.name]?.retiredAt ?? Date.now();
    retained[entry.name] = { retiredAt };
    log(`retained retired workspace ${entry.name}`);
    if (live !== null && !live.some((cwd) => inside(dir, cwd))) unused.push({ dir, name: entry.name, retiredAt });
  }
  unused.sort((a, b) => a.retiredAt - b.retiredAt || a.name.localeCompare(b.name));
  for (const retired of unused.slice(0, Math.max(0, unused.length - 32))) {
    const current = await liveCwds(paseoHome, home);
    if (current.some((cwd) => inside(retired.dir, cwd))) continue;
    // Routing roots are empty. Refuse to remove unexpected contents.
    try { await rmdir(retired.dir); }
    catch (error) { if (error.code !== "ENOTEMPTY" && error.code !== "EEXIST") throw error; continue; }
    delete retained[retired.name];
  }
  // Label entries of active and retired workspaces carry over; others go with their directories.
  const known = previous.labels && typeof previous.labels === "object" && !Array.isArray(previous.labels) ? previous.labels : {};
  const labels = {};
  for (const dir of [...active, ...Object.keys(retained)]) { const entry = labelEntry(known[dir]); if (entry) labels[dir] = entry; }
  const save = () => atomic(stateFile, `${JSON.stringify({ retired: retained, directories: [...active], labels })}\n`);
  // On-demand clones are first-class: shared clones under ~/code last until pod replacement.
  await save();
  // Labels follow the state write, so label failures cannot hold it back.
  if (all.length) {
    const before = JSON.stringify(labels);
    const relabels = await planLabels({ workspaces: all, labels, root, exec, log, now });
    // Pending labels are saved before any rename, so a rename that lands is never taken for a hand edit.
    if (relabels.length || JSON.stringify(labels) !== before) await save();
    if (relabels.length) {
      await applyLabels({ relabels, labels, exec, log, now });
      await save();
    }
  }
  // Preserve main's one-time manifest prefetch, independent of workspace sources.
  if (prefetch) await sync({ repos, home, exec, log, attempts: 1, delayMs: 0 });
  return { state: "synced", workspaces: workspaces.length, shared: shared.length };
}

const LABEL_CHARS = 64;
const LABEL_TIMEOUT_MS = 30_000;
const LABEL_RETRY_MS = 60_000;
const LABEL_RETRY_MAX_MS = 60 * 60_000;
// Control characters and the invisible format characters of `speakers::invisible`
// (bidirectional controls, zero-width and invisible marks). ZWNJ and ZWJ stay.
const HIDDEN = /[\p{Cc}\u00AD\u061C\u180E\u200B\u200E\u200F\u202A-\u202E\u2060-\u2064\u2066-\u206F\uFEFF\uFFF9-\uFFFB]/gu;

/**
 * The Paseo label for a workspace's community-readable `name`, cleaned as
 * `speakers::name` cleans profile names, or null for Paseo's default (the
 * directory name). The CLI reports the slug as the name of a record without one.
 */
export function workspaceLabel(ws) {
  if (typeof ws.name !== "string" || ws.name === ws.slug) return null;
  const label = [...ws.name.replace(HIDDEN, "")].slice(0, LABEL_CHARS).join("").trim();
  return label && label !== ws.directory ? label : null;
}

const labelEntry = (entry) => {
  if (!entry || typeof entry !== "object" || typeof entry.projectId !== "string") return null;
  if (entry.manual === true) return { projectId: entry.projectId, manual: true };
  if (typeof entry.label !== "string") return null;
  const valid = { projectId: entry.projectId, label: entry.label };
  if (typeof entry.pending === "string") Object.assign(valid, { pending: entry.pending, failures: Number.isSafeInteger(entry.failures) ? entry.failures : 0, retryAt: Number.isFinite(entry.retryAt) ? entry.retryAt : 0 });
  return valid;
};

/**
 * Decide each active workspace's label in `labels`. A Paseo name that already
 * equals the label is in sync. Otherwise the daemon expects Paseo's default
 * (the directory) until it applies a label, then the last label it applied.
 * Any other name was set by hand in Paseo: that workspace becomes manual and
 * is not relabelled while its name differs. A lost entry falls back to the
 * default, so it can only release a label, never overwrite one.
 */
async function planLabels({ workspaces, labels, root, exec, log, now }) {
  const listed = await exec("paseo", ["project", "ls", "--json"], LABEL_TIMEOUT_MS);
  let projects = null;
  if (listed.code === 0) {
    try { const parsed = JSON.parse(listed.stdout); if (Array.isArray(parsed)) projects = parsed; } catch { /* Kept below. */ }
  }
  const relabels = [];
  for (const ws of workspaces) {
    const dir = path.join(root, ws.directory);
    const project = projects?.find((p) => typeof p?.path === "string" && path.resolve(p.path) === dir && typeof p.projectId === "string" && typeof p.name === "string");
    // Unknown this tick: the carried entry stays, and the next tick retries.
    if (!project) continue;
    let entry = labels[ws.directory]?.projectId === project.projectId ? labels[ws.directory] : null;
    const label = workspaceLabel(ws);
    const shown = label ?? ws.directory;
    if (project.name === shown) {
      if (entry?.manual) log(`the Paseo label of ${ws.directory} matches its workspace name; the daemon manages it again`);
      labels[ws.directory] = { projectId: project.projectId, label: shown };
      continue;
    }
    if (entry?.manual) continue;
    // A pending rename that Paseo shows landed after its reply was lost.
    const landed = entry?.pending === project.name;
    const expected = landed ? entry.pending : entry?.label ?? ws.directory;
    if (project.name !== expected) {
      log(`the Paseo label of ${ws.directory} was set by hand; the daemon leaves it`);
      labels[ws.directory] = { projectId: project.projectId, manual: true };
      continue;
    }
    const retry = entry?.pending !== undefined && !landed ? { failures: entry.failures, retryAt: entry.retryAt } : { failures: 0, retryAt: 0 };
    labels[ws.directory] = { projectId: project.projectId, label: expected, pending: shown, ...retry };
    if (retry.retryAt <= now()) relabels.push({ directory: ws.directory, projectId: project.projectId, label });
  }
  if (projects === null) log("could not read Paseo projects; labels retry on the next tick");
  return relabels.sort((a, b) => labels[a.directory].failures - labels[b.directory].failures || a.directory.localeCompare(b.directory));
}

/**
 * Apply planned labels through Paseo's project rename. A failure is logged,
 * backs off and stays pending; the rest wait for the next tick, so a hung
 * daemon costs one timeout per tick.
 */
async function applyLabels({ relabels, labels, exec, log, now }) {
  for (const { directory, projectId, label } of relabels) {
    const args = label === null ? ["project", "rename", "--json", projectId, "--reset"] : ["project", "rename", "--json", "--", projectId, label];
    if ((await exec("paseo", args, LABEL_TIMEOUT_MS)).code === 0) {
      labels[directory] = { projectId, label: labels[directory].pending };
      log(`set the Paseo label of ${directory}`);
      continue;
    }
    const entry = labels[directory];
    const delay = Math.min(LABEL_RETRY_MS * 2 ** entry.failures, LABEL_RETRY_MAX_MS);
    labels[directory] = { ...entry, failures: entry.failures + 1, retryAt: now() + delay };
    log(`could not set the Paseo label of ${directory}; retrying in ${Math.round(delay / 1000)} s`);
    break;
  }
}

/** A slow run skips subsequent ticks, rather than overlapping filesystem edits. */
export function createSync(options) {
  let running = false;
  let prefetch = true;
  return async () => {
    if (running) return { state: "skipped" };
    running = true;
    try {
      const result = await syncWorkspaces({ ...options, prefetch });
      if (result.state === "synced") prefetch = false;
      return result;
    } finally { running = false; }
  };
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  const log = (message) => process.stderr.write(`paseo-workspaces: ${message}\n`);
  const tick = createSync({ owner: process.env.BUZZ_PASEO_OWNER, home: process.env.HOME, paseoHome: process.env.PASEO_HOME, log });
  const check = () => tick().catch(() => log("sync failed; retrying on the next tick"));
  setInterval(check, 60_000);
  await check();
}
