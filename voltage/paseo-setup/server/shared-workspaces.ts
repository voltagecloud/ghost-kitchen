import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { chmod, lstat, mkdir, open, readFile, realpath, rename, rm, rmdir } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import { randomUUID } from "node:crypto";

// Personal-host mirror of voltage/images/paseo-daemon/workspaces.mjs for shared channels.
// The Ghost Kitchen CLI owns signatures, channel policy, ordering, caps and names; this only
// creates empty routing folders, registers them as Paseo projects and labels them.

export type Result = { code: number | null; stdout: string };
/** Runs the bundled Ghost Kitchen CLI, with its arguments after `buzz`. */
export type BuzzRun = (args: string[], input?: string, timeout?: number) => Promise<Result>;
/** Runs the `paseo` CLI. */
export type PaseoExec = (args: string[], timeout?: number) => Promise<Result>;
export type SharedOutcome =
  | { state: "synced"; shared: number }
  | { state: "read_failed" | "register_failed" | "cli_missing" | "skipped" | "unchanged" };

const MAX_SHARED = 32;
const MAX_OWNED = 32;
const CHANNEL_UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const STEP_MS = 30_000;
const MAX_OUTPUT = 1024 * 1024;
const LABEL_CHARS = 64;
const LABEL_RETRY_MS = 60_000;
const LABEL_RETRY_MAX_MS = 60 * 60_000;
// Control characters and invisible format characters, as `speakers::invisible` (ZWNJ and ZWJ stay).
const HIDDEN = /[\p{Cc}­؜᠎​‎‏‪-‮⁠-⁤⁦-⁯﻿￹-￻]/gu;

/** Exit code when no `paseo` CLI was found on this host. */
export const CLI_MISSING = -127;
const CLI_PROBE_RETRY_MS = 10 * 60_000;

/**
 * Where the `paseo` CLI may be: `BUZZ_PASEO_BIN`, then `PATH`, then the usual
 * install folders. Paseo Desktop does not always put its CLI on the daemon's
 * `PATH`.
 */
export function paseoCandidates(env = process.env, home = homedir()): string[] {
  const found = [env.BUZZ_PASEO_BIN, "paseo",
    path.join(home, ".local", "bin", "paseo"), "/usr/local/bin/paseo", "/opt/homebrew/bin/paseo",
    path.join(home, ".npm-global", "bin", "paseo")];
  return [...new Set(found.filter((bin): bin is string => typeof bin === "string" && bin.length > 0))];
}

/** Run `bin args` with bounded output; the whole process group dies at exit. */
const runBin = (bin: string, args: string[], timeout: number): Promise<{ code: number | null; stdout: string }> =>
  new Promise((resolve) => {
    const child = spawn(bin, args, { detached: true, stdio: ["ignore", "pipe", "ignore"] });
    let stdout = "", bytes = 0, failed = false;
    const kill = () => { try { if (child.pid) process.kill(-child.pid, "SIGKILL"); } catch { /* Already gone. */ } };
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk: string) => {
      bytes += Buffer.byteLength(chunk);
      if (bytes > MAX_OUTPUT) { failed = true; kill(); } else stdout += chunk;
    });
    const timer = setTimeout(() => { failed = true; kill(); }, timeout);
    child.on("error", () => { clearTimeout(timer); resolve({ code: -1, stdout: "" }); });
    child.on("close", (code) => { clearTimeout(timer); kill(); resolve({ code: failed ? -1 : code, stdout }); });
  });

/**
 * A `paseo` runner that finds the CLI once: the first candidate whose
 * `--version` exits 0. With none, every call returns [`CLI_MISSING`] until a
 * new probe, at most every 10 minutes, finds one.
 */
export function createPaseoExec(options: { candidates?: () => string[]; now?: () => number } = {}): PaseoExec {
  const candidates = options.candidates ?? (() => paseoCandidates());
  const now = options.now ?? Date.now;
  let bin: string | null = null;
  let retryAt = 0;
  return async (args, timeout = STEP_MS) => {
    if (!bin) {
      if (now() < retryAt) return { code: CLI_MISSING, stdout: "" };
      for (const candidate of candidates()) {
        if ((await runBin(candidate, ["--version"], 10_000)).code === 0) { bin = candidate; break; }
      }
      if (!bin) { retryAt = now() + CLI_PROBE_RETRY_MS; return { code: CLI_MISSING, stdout: "" }; }
    }
    const result = await runBin(bin, args, timeout);
    // A CLI that vanished (an app update) is found again on the next call.
    if (result.code === -1 && result.stdout === "") bin = null;
    return result;
  };
}

/** The default `paseo` runner. */
export const paseoExec: PaseoExec = createPaseoExec();

type Label = { projectId: string; manual?: true; label?: string; pending?: string; failures?: number; retryAt?: number };
type State = { directories: string[]; labels: Record<string, Label> };
type Entry = { name: string; directory: string };

const labelEntry = (entry: unknown): Label | null => {
  const e = entry as Record<string, unknown> | null;
  if (!e || typeof e !== "object" || typeof e.projectId !== "string") return null;
  if (e.manual === true) return { projectId: e.projectId, manual: true };
  if (typeof e.label !== "string") return null;
  const valid: Label = { projectId: e.projectId, label: e.label };
  if (typeof e.pending === "string") Object.assign(valid, { pending: e.pending, failures: Number.isSafeInteger(e.failures) ? e.failures : 0, retryAt: Number.isFinite(e.retryAt) ? e.retryAt : 0 });
  return valid;
};

/** The Paseo label for a channel name, cleaned like profile names, or null for Paseo's default. */
export function sharedLabel(entry: Entry): string | null {
  const label = [...entry.name.replace(HIDDEN, "")].slice(0, LABEL_CHARS).join("").trim();
  return label && label !== entry.directory ? label : null;
}

/** Validate the CLI list. Returns the shared entries, or null when the output is not a `--with-shared` object. Throws on invalid output. */
export function parseList(stdout: string): Entry[] | null {
  const parsed = JSON.parse(stdout);
  // An older CLI prints the owned-only array: shared state is unknown.
  if (Array.isArray(parsed)) return null;
  if (!parsed || typeof parsed !== "object" || !Array.isArray(parsed.workspaces) || !Array.isArray(parsed.shared)) throw new Error("invalid");
  const { workspaces, shared } = parsed;
  if (workspaces.length > MAX_OWNED || shared.length > MAX_SHARED) throw new Error("invalid");
  for (const ws of workspaces) {
    if (!ws || typeof ws.directory !== "string" || !ws.directory || ws.directory === "." || ws.directory === ".." || path.basename(ws.directory) !== ws.directory ||
        ws.directory.startsWith("@") || !Array.isArray(ws.sources)) throw new Error("invalid");
  }
  const seen = new Set<string>();
  for (const entry of shared) {
    if (!entry || typeof entry.channel !== "string" || !CHANNEL_UUID.test(entry.channel) || entry.directory !== `@${entry.channel}` ||
        typeof entry.name !== "string" || typeof entry.can_post !== "boolean" || seen.has(entry.directory)) throw new Error("invalid");
    seen.add(entry.directory);
  }
  // Owned workspaces win on conflict.
  const owned = new Set<string>(workspaces.map((ws: { directory: string }) => ws.directory));
  return shared.filter((entry: Entry) => !owned.has(entry.directory)).map((entry: Entry) => ({ name: entry.name, directory: entry.directory }));
}

async function managed(target: string) {
  await mkdir(target, { recursive: true, mode: 0o700 });
  if (await realpath(target) !== target || !(await lstat(target)).isDirectory()) throw new Error("managed directory must not be a symlink");
  // Private to this user even if the folder existed before.
  await chmod(target, 0o700);
}

export async function privateConfigDirectory(directory: string) {
  await mkdir(directory, { recursive: true, mode: 0o700 });
  const info = await lstat(directory);
  if (!info.isDirectory() || info.uid !== process.getuid?.() || (info.mode & 0o077) !== 0) throw new Error("The Ghost Kitchen Setup directory must be private to the Paseo host user.");
}

/** Shared-channel state of one owner and relay, private to the host user. */
export function sharedStateStore(directory = path.join(homedir(), ".config", "buzz-paseo-setup")) {
  const file = (key: { owner: string; relay: string }) =>
    path.join(directory, `shared-workspaces-${createHash("sha256").update(`${key.relay}\n${key.owner}`).digest("hex").slice(0, 32)}.json`);
  return {
    async load(key: { owner: string; relay: string }): Promise<State> {
      const empty: State = { directories: [], labels: {} };
      let handle;
      try { handle = await open(file(key), constants.O_RDONLY | constants.O_NOFOLLOW); }
      catch (error) { if ((error as NodeJS.ErrnoException).code === "ENOENT") return empty; throw error; }
      try {
        const info = await handle.stat();
        if (!info.isFile() || info.uid !== process.getuid?.() || (info.mode & 0o077) !== 0 || info.size > 256 * 1024) throw new Error("unreadable shared workspace state");
        const saved = JSON.parse(await handle.readFile("utf8"));
        const directories = Array.isArray(saved.directories) ? saved.directories.filter((d: unknown): d is string => typeof d === "string" && d.startsWith("@")) : [];
        const labels: Record<string, Label> = {};
        if (saved.labels && typeof saved.labels === "object" && !Array.isArray(saved.labels))
          for (const dir of directories) { const entry = labelEntry(saved.labels[dir]); if (entry) labels[dir] = entry; }
        return { directories, labels };
      } finally { await handle.close(); }
    },
    async save(key: { owner: string; relay: string }, state: State) {
      const temporary = `${file(key)}.${randomUUID()}.tmp`;
      try {
        await privateConfigDirectory(directory);
        const handle = await open(temporary, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
        try { await handle.writeFile(JSON.stringify(state)); await handle.sync(); } finally { await handle.close(); }
        await rename(temporary, file(key));
      } catch (error) { await rm(temporary, { force: true }).catch(() => undefined); throw error; }
    },
  };
}

type Project = { projectId: string; name: string; path: string };
async function listProjects(exec: PaseoExec): Promise<Project[] | null> {
  const listed = await exec(["project", "ls", "--json"], STEP_MS);
  if (listed.code !== 0) return null;
  try { const parsed = JSON.parse(listed.stdout); return Array.isArray(parsed) ? parsed : null; } catch { return null; }
}
const projectAt = (projects: Project[] | null, dir: string) =>
  projects?.find((p) => typeof p?.path === "string" && path.resolve(p.path) === dir && typeof p.projectId === "string" && typeof p.name === "string");

/** Decide each entry's label, as the hosted daemon does: a hand-set Paseo name is never overwritten. */
function planLabels(entries: Entry[], labels: Record<string, Label>, projects: Project[] | null, root: string, now: number) {
  const relabels: { directory: string; projectId: string; label: string | null }[] = [];
  for (const ws of entries) {
    const project = projectAt(projects, path.join(root, ws.directory));
    if (!project) continue;
    const entry = labels[ws.directory]?.projectId === project.projectId ? labels[ws.directory] : null;
    const label = sharedLabel(ws);
    const shown = label ?? ws.directory;
    if (project.name === shown) { labels[ws.directory] = { projectId: project.projectId, label: shown }; continue; }
    if (entry?.manual) continue;
    const landed = entry?.pending === project.name;
    const expected = landed ? entry!.pending! : entry?.label ?? ws.directory;
    if (project.name !== expected) { labels[ws.directory] = { projectId: project.projectId, manual: true }; continue; }
    const retry = entry?.pending !== undefined && !landed ? { failures: entry.failures ?? 0, retryAt: entry.retryAt ?? 0 } : { failures: 0, retryAt: 0 };
    labels[ws.directory] = { projectId: project.projectId, label: expected, pending: shown, ...retry };
    if (retry.retryAt <= now) relabels.push({ directory: ws.directory, projectId: project.projectId, label });
  }
  return relabels.sort((a, b) => (labels[a.directory].failures ?? 0) - (labels[b.directory].failures ?? 0) || a.directory.localeCompare(b.directory));
}

async function applyLabels(relabels: ReturnType<typeof planLabels>, labels: Record<string, Label>, exec: PaseoExec, now: () => number) {
  for (const { directory, projectId, label } of relabels) {
    const args = label === null ? ["project", "rename", "--json", projectId, "--reset"] : ["project", "rename", "--json", "--", projectId, label];
    if ((await exec(args, STEP_MS)).code === 0) { labels[directory] = { projectId, label: labels[directory].pending }; continue; }
    const entry = labels[directory];
    const failures = entry.failures ?? 0;
    labels[directory] = { ...entry, failures: failures + 1, retryAt: now() + Math.min(LABEL_RETRY_MS * 2 ** failures, LABEL_RETRY_MAX_MS) };
    break; // The rest wait for the next tick.
  }
}

/**
 * One reconcile of the shared channel folders. A failed list changes nothing;
 * an older CLI changes nothing for shared channels; a channel gone from a
 * successful list leaves the active set, its folder kept unless empty.
 */
export async function reconcileShared(options: {
  run: BuzzRun;
  exec?: PaseoExec;
  home?: string;
  key: { owner: string; relay: string };
  store?: ReturnType<typeof sharedStateStore>;
  log?: (message: string) => void;
  now?: () => number;
}): Promise<SharedOutcome> {
  const { run, exec = paseoExec, key, store = sharedStateStore(), log = () => {}, now = Date.now } = options;
  let shared: Entry[] | null;
  try {
    const listed = await run(["paseo", "workspace", "list", "--with-shared"], "", STEP_MS);
    if (listed.code !== 0) throw new Error("list failed");
    shared = parseList(listed.stdout);
  } catch {
    log("workspace list failed or invalid; kept all previous state");
    return { state: "read_failed" };
  }
  if (shared === null) return { state: "unchanged" };
  const home = await realpath(options.home ?? homedir());
  const root = path.join(home, "workspaces");
  await managed(root);
  const previous = await store.load(key);
  const active = new Set(shared.map((entry) => entry.directory));
  for (const entry of shared) await managed(path.join(root, entry.directory));
  // Register before saving: a project that exists but is not in state is adopted next tick.
  if ((await exec(["--version"], STEP_MS)).code === CLI_MISSING) {
    log("the Paseo CLI was not found; set BUZZ_PASEO_BIN to its path or install @getpaseo/cli. Shared folders exist but are not registered as projects yet");
    return { state: "cli_missing" };
  }
  let projects = await listProjects(exec);
  if (projects === null) { log("could not read Paseo projects"); return { state: "register_failed" }; }
  for (const entry of shared) {
    const dir = path.join(root, entry.directory);
    if (projectAt(projects, dir)) continue;
    if ((await exec(["project", "create", dir], STEP_MS)).code !== 0) { log(`could not register ${entry.directory}`); return { state: "register_failed" }; }
  }
  // Retire: drop from state, keep the folder; an empty one goes, user files never.
  for (const dir of previous.directories) {
    if (active.has(dir) || !CHANNEL_UUID.test(dir.slice(1)) || path.basename(dir) !== dir) continue;
    try { await rmdir(path.join(root, dir)); }
    catch (error) { const code = (error as NodeJS.ErrnoException).code; if (code !== "ENOTEMPTY" && code !== "EEXIST" && code !== "ENOENT") throw error; }
  }
  const labels: Record<string, Label> = {};
  for (const dir of active) if (previous.labels[dir]) labels[dir] = previous.labels[dir];
  const save = () => store.save(key, { directories: [...active], labels });
  await save();
  if (shared.length) {
    projects = await listProjects(exec);
    const before = JSON.stringify(labels);
    const relabels = planLabels(shared, labels, projects, root, now());
    // Pending labels are saved before any rename, so a rename that lands is never taken for a hand edit.
    if (relabels.length || JSON.stringify(labels) !== before) await save();
    if (relabels.length) { await applyLabels(relabels, labels, exec, now); await save(); }
  }
  return { state: "synced", shared: shared.length };
}

/** A slow run skips later ticks rather than overlapping filesystem edits. */
export function createSharedReconciler(options: {
  run: BuzzRun;
  /** The enrolled owner and relay, or null when Setup has no identity yet. */
  identity: () => Promise<{ owner: string; relay: string } | null>;
  exec?: PaseoExec;
  home?: string;
  store?: ReturnType<typeof sharedStateStore>;
  log?: (message: string) => void;
}) {
  let running = false;
  return async (): Promise<SharedOutcome> => {
    if (running) return { state: "skipped" };
    running = true;
    try {
      const key = await options.identity();
      if (!key) return { state: "unchanged" };
      return await reconcileShared({ ...options, key });
    } catch {
      options.log?.("shared workspace reconcile failed; retrying on the next tick");
      return { state: "read_failed" };
    } finally { running = false; }
  };
}
