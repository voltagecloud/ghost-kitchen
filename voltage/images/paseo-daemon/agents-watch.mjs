#!/usr/bin/env node
// Keep the daemon's Buzz remote-agent providers in step with the manager's
// agent list without restarting the daemon. Kubernetes refreshes the mounted
// copy of the daemon Secret's BUZZ_PASEO_AGENTS key after the manager changes
// it; the daemon reconciles providers and native profiles during `paseo reload`.
// It also drives the conversation restore (restore.mjs): every configured
// provider at startup and each provider that a reload adds, with retries.
// Cheap comparisons detect managed profile drift before requesting a reload. Invalid input keeps the
// current providers. It also caches each owned agent's relay `about`, which
// managed profile notes use as a one-time seed, without blocking checks, reloads or restores.
// It also watches the mounted work accounts file: a change to an account's id,
// provider or alias changes its provider entry and requests a reload. Token
// changes do not: each account launcher re-reads the file and stops its
// session when the token is cleared or replaced.
// Never prints secret values.
import { spawn } from "node:child_process";
import { readFile, rename, writeFile } from "node:fs/promises";
import path from "node:path";
import { isDeepStrictEqual } from "node:util";
import { fileURLToPath } from "node:url";
import { withAgents, buzzProviders, HEX_PUBKEY } from "./providers.mjs";
import { configuredOwnedAgents, readAbouts as readAboutCache } from "./managed-config.mjs";
import { ABOUTS_FILE, profileNote, reconcileNativeProfiles } from "./native-profiles.mjs";
import { buzzProvidersFromConfig, createRestorer, daemonPass, restorable } from "./restore.mjs";
import { watchInputs } from "./input-watch.mjs";
import { applyWorkAccounts, assistantPolicy, loadWorkAccounts, workAccountsFile, SHARED_GRANT } from "./assistant-providers.mjs";

const MAX_FILE_BYTES = 256 * 1024;
const RELOAD_TIMEOUT_MS = 60_000;
const ABOUT_REFRESH_MS = 5 * 60_000;
const ABOUT_RETRY_MS = 30_000;
const ABOUT_TIMEOUT_MS = 15_000;
// The relay caps event content at 64 KiB (NIP-11 max_content_len); 64 agents.
const MAX_ABOUT_OUTPUT_BYTES = 8 * 1024 * 1024;

/** The canonical text of the last roster applied, used to identify new agents. */
const canonical = (agents) => JSON.stringify(agents);

/**
 * Ids of the agents in `agents` that `applied` does not have. A changed
 * agent is not added: Paseo already has its conversations as agents.
 */
function addedIds(agents, applied) {
  let before = [];
  try { before = JSON.parse(applied ?? "[]"); } catch { /* Nothing was applied. */ }
  const previous = new Set((Array.isArray(before) ? before : []).map((agent) => agent?.id));
  return agents.filter((agent) => !previous.has(agent.id)).map((agent) => agent.id);
}

/**
 * One check. `state.applied` is the canonical list last applied. Returns the
 * new state and what happened: "unchanged", "invalid", "reload_failed"
 * or "reloaded". A reload also returns `added`, the ids of new agents.
 * `readWorkAccounts` resolves a `loadWorkAccounts` result; the account
 * providers it implies are part of the drift check. Provider entries hold no
 * token, so a token-only change is not drift. Without it, accounts are not checked.
 */
export async function checkOnce({ state, readAgents, readConfig, reload, owner, log, readAbouts = async () => new Map(),
  readWorkAccounts, policy = assistantPolicy() }) {
  const text = await readAgents();
  // An invalid file keeps the current account providers, like the reload hook.
  const accounts = readWorkAccounts ? await readWorkAccounts() : { error: "not watched" };
  // The reload hook reads the same cache, so an about change is drift.
  const abouts = await readAbouts();
  let agents;
  try {
    if (text !== null && Buffer.byteLength(text) > MAX_FILE_BYTES) throw new Error("the agent list is too large");
    agents = text === null ? null : JSON.parse(text);
    if (text !== null) buzzProviders(agents, owner, []);
  } catch (error) {
    log(`ignored the agent list: ${error.message.slice(0, 200)}`);
    return { state, outcome: "invalid" };
  }

  // Validate before requesting a reload; the queued hook re-reads fresh inputs.
  let next, current;
  try {
    current = await readConfig();
    next = applyWorkAccounts(current, accounts, policy);
    if (owner) {
      const roster = text === null ? configuredOwnedAgents(current, owner) : agents;
      next = reconcileNativeProfiles(withAgents(next, roster, owner), roster, owner, abouts);
    }
  } catch (error) {
    log(`kept the current agents: ${error.message.slice(0, 200)}`);
    return { state, outcome: "invalid" };
  }
  if (!state.reloadPending && isDeepStrictEqual(next, current)) {
    const applied = configuredOwnedAgents(current, owner);
    return { state: { applied: canonical(applied), reloadPending: false },
      outcome: "unchanged", added: addedIds(applied, state.applied) };
  }
  // The daemon reload hook reads and reconciles the mounted inputs inside its
  // config mutation queue. Never race native profile edits with an external write.
  let success = false;
  try { success = await reload(); } catch { /* Preserve retry state below. */ }
  if (!success) {
    log("paseo reload failed; retrying on the next check");
    return { state: { ...state, reloadPending: true }, outcome: "reload_failed" };
  }
  if (canonical(agents) !== state.applied) {
    log("reloaded Buzz and work account providers, native profiles");
  }
  // Reload re-reads its inputs under the daemon queue. Observe its persisted
  // result before marking providers applied or scheduling conversation restore.
  const applied = configuredOwnedAgents(await readConfig(), owner);
  return { state: { applied: canonical(applied), reloadPending: false }, outcome: "reloaded", added: addedIds(applied, state.applied) };
}

/**
 * One loop iteration: `checkOnce`, queue the added providers on `restorer`
 * (from `createRestorer`), and start its due restore attempts and any due
 * about refresh on `abouts` (from `createAboutRefresher`). Returns the check,
 * without waiting for either.
 */
export async function watchOnce({ restorer, abouts, ...check }) {
  let result;
  try {
    result = await checkOnce(check);
    if (result.added?.length) restorer.add(result.added);
    return result;
  } finally {
    // Not awaited: an attempt can take minutes, and checks continue meanwhile.
    restorer.tick();
    abouts?.tick(agentKeys((result?.state ?? check.state).applied));
  }
}

/** The distinct agent pubkeys of a canonical applied roster. */
function agentKeys(applied) {
  try {
    const agents = JSON.parse(applied ?? "[]");
    return Array.isArray(agents) ? [...new Set(agents.map((agent) => agent?.agent).filter((key) => HEX_PUBKEY.test(key)))].sort() : [];
  } catch { return []; }
}

/**
 * Read the `about` of each agent in `pubkeys` with one `buzz users get`.
 * Returns a Map with an entry only for an agent whose profile event the
 * relay returned once, authored by that agent's key; an agent with no event,
 * or with several, stays unknown. A profile without `about` maps to "".
 */
export async function fetchAbouts(pubkeys, run) {
  const output = await run(["--format", "json", "users", "get", ...pubkeys.flatMap((key) => ["--pubkey", key])]);
  let profiles;
  try { profiles = JSON.parse(output); } catch { throw new Error("unparseable users get output"); }
  if (!Array.isArray(profiles)) throw new Error("unexpected users get output");
  const found = new Map(), repeated = new Set();
  for (const profile of profiles) {
    // `users get` sets `pubkey` from the event author, not the content.
    const pubkey = profile?.pubkey;
    if (!pubkeys.includes(pubkey)) continue;
    if (found.has(pubkey)) repeated.add(pubkey);
    found.set(pubkey, profileNote(profile.about));
  }
  for (const pubkey of repeated) found.delete(pubkey);
  return found;
}

/**
 * Keep the about cache current. `tick(pubkeys)` starts one refresh, never
 * awaited by the caller, when none is running and either a roster agent was
 * not in the last lookup or the refresh interval has passed. A failed lookup
 * leaves the cache unchanged and retries with backoff. A successful one
 * rewrites the cache with returned abouts only. Roster removal invalidates
 * cached defaults, including an empty roster, and fences in-flight lookups.
 */
export function createAboutRefresher({ fetch, readCache, writeCache, log, now = Date.now,
  refreshMs = ABOUT_REFRESH_MS, retryMs = ABOUT_RETRY_MS, readEnrollments = async () => ({}) }) {
  let looked = new Set(), running = false, dueAt = 0, failures = 0;
  let roster = [], generation = 0, pruningVersion = -1, prunePending = true, writing = Promise.resolve();
  const removed = new Set();
  // Serialize atomic cache replacements, including invalidation during a lookup.
  const persist = (version, build, enrollments) => {
    const task = writing.then(async () => {
      if (version !== generation) return;
      const cached = await readCache();
      if (version !== generation) return;
      const abouts = build(cached);
      const bound = Object.fromEntries(Object.keys(abouts).filter((key) => (enrollments ?? cached.enrollments)?.[key])
        .map((key) => [key, (enrollments ?? cached.enrollments)[key]]));
      if (!isDeepStrictEqual(abouts, Object.fromEntries(cached)) || !isDeepStrictEqual(bound, cached.enrollments ?? {})) {
        await writeCache({ version: 1, abouts, ...(Object.keys(bound).length ? { enrollments: bound } : {}) });
      }
    });
    writing = task.catch(() => {});
    return task;
  };
  return {
    tick(pubkeys) {
      const keys = [...pubkeys].sort();
      if (canonical(keys) !== canonical(roster)) {
        for (const key of roster) if (!keys.includes(key)) removed.add(key);
        roster = keys;
        looked = new Set([...looked].filter((key) => keys.includes(key)));
        generation++;
        prunePending = true;
      }
      const version = generation;
      let prune = null;
      if (prunePending && pruningVersion !== version) {
        pruningVersion = version;
        prune = persist(version, (cached) => Object.fromEntries(
          keys.filter((key) => !removed.has(key) && cached.has(key)).map((key) => [key, cached.get(key)]),
        )).then(() => { if (version === generation) { prunePending = false; removed.clear(); } })
          .finally(() => { if (pruningVersion === version) pruningVersion = -1; });
      }
      const ready = !running && keys.length &&
        (keys.some((key) => !looked.has(key)) || now() >= dueAt);
      if (!ready && !prune) return null;
      if (ready) running = true;
      return (async () => {
        try {
          await prune;
          if (!ready || version !== generation) return;
          const enrollments = await readEnrollments();
          const found = await fetch(keys);
          if (version !== generation) return;
          // Missing profiles are unknown. Existing notes survive via the ledger;
          // they must not become cached defaults for a later re-enrollment.
          await persist(version, () => Object.fromEntries(keys.filter((key) => found.has(key))
            .map((key) => [key, found.get(key)])), enrollments);
          if (version !== generation) return;
          for (const key of keys) removed.delete(key);
          failures = 0;
          dueAt = now() + refreshMs;
        } catch (error) {
          if (version === generation) {
            failures += 1;
            dueAt = now() + Math.min(refreshMs, retryMs * 2 ** (failures - 1));
          }
          log(`agent about lookup failed; keeping profile notes and retrying: ${String(error?.message ?? error).slice(0, 200)}`);
        } finally {
          if (ready) {
            if (version === generation) looked = new Set(keys);
            running = false;
          }
        }
      })();
    },
  };
}

/** Run `buzz` with a deadline and bounded output; resolve its stdout. */
export function buzz(args, { timeoutMs = ABOUT_TIMEOUT_MS, maxBytes = MAX_ABOUT_OUTPUT_BYTES } = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn("buzz", args, { stdio: ["ignore", "pipe", "ignore"], detached: true });
    const chunks = [];
    let bytes = 0, overflow = false;
    const kill = () => { try { process.kill(-child.pid, "SIGKILL"); } catch { /* Already exited. */ } };
    const timer = setTimeout(kill, timeoutMs);
    child.stdout.on("data", (chunk) => {
      bytes += chunk.length;
      if (bytes > maxBytes) { overflow = true; kill(); }
      else chunks.push(chunk);
    });
    child.on("error", (error) => { clearTimeout(timer); reject(error); });
    child.on("close", (code) => {
      clearTimeout(timer);
      if (code === 0 && !overflow) resolve(Buffer.concat(chunks).toString("utf8"));
      else reject(new Error(overflow ? "buzz users get output too large" : "buzz users get failed or timed out"));
    });
  });
}

function reloadDaemon() {
  return new Promise((resolve) => {
    const child = spawn("paseo", ["reload"], { stdio: "ignore" });
    const timer = setTimeout(() => child.kill("SIGKILL"), RELOAD_TIMEOUT_MS);
    child.on("error", () => { clearTimeout(timer); resolve(false); });
    child.on("close", (code) => { clearTimeout(timer); resolve(code === 0); });
  });
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  const file = process.env.BUZZ_PASEO_AGENTS_FILE ?? "/etc/paseo-buzz/agents/agents.json";
  const configFile = path.join(process.env.PASEO_HOME, "config.json");
  const intervalMs = 30_000;
  const log = (message) => process.stderr.write(`paseo-agents-watch: ${message}\n`);
  const readAgents = async () => {
    try { return await readFile(file, "utf8"); } catch { return null; }
  };
  const readConfig = async () => JSON.parse(await readFile(configFile, "utf8"));
  const aboutsFile = path.join(process.env.PASEO_HOME, ABOUTS_FILE);
  const readAbouts = () => readAboutCache(process.env);
  const abouts = createAboutRefresher({
    readEnrollments: async () => Object.fromEntries(((await readConfig()).daemon?.buzzManagedAgentProfiles?.profiles ?? [])
      .map((entry) => [entry.agent, entry.enrollment])),
    fetch: (pubkeys) => fetchAbouts(pubkeys, (args) => buzz(args)),
    // Checks and the reload hook read the cache; replace it atomically.
    readCache: readAbouts,
    writeCache: async (cache) => {
      await writeFile(`${aboutsFile}.tmp`, `${JSON.stringify(cache)}\n`, { mode: 0o600 });
      await rename(`${aboutsFile}.tmp`, aboutsFile);
    },
    log,
  });
  // Startup already applied the environment's list.
  let state = { applied: (() => {
    try { return canonical(JSON.parse(process.env.BUZZ_PASEO_AGENTS || "[]")); } catch { return null; }
  })() };
  // Log an unreadable or invalid accounts file once per distinct problem.
  let accountsProblem = null;
  const readWorkAccounts = async () => {
    const loaded = await loadWorkAccounts(process.env);
    if (loaded.error !== undefined && loaded.error !== accountsProblem) log(`kept the work account providers: ${loaded.error}`);
    accountsProblem = loaded.error ?? null;
    return loaded;
  };
  const policy = assistantPolicy(process.env);
  const restoreLog = (message) => process.stderr.write(`paseo-restore: ${message}\n`);
  const restorer = createRestorer({ pass: daemonPass(restoreLog), log: restoreLog });
  try {
    restorer.add(restorable(await buzzProvidersFromConfig(configFile)).map((provider) => provider.id));
  } catch (error) {
    restoreLog(`could not read the providers: ${String(error?.message ?? error).slice(0, 200)}`);
  }
  watchInputs([file, workAccountsFile(process.env), SHARED_GRANT, configFile, aboutsFile], async () => {
    try {
      ({ state } = await watchOnce({ state, readAgents, readConfig, readAbouts, readWorkAccounts, policy,
        reload: reloadDaemon, owner: process.env.BUZZ_PASEO_OWNER ?? "", log, restorer, abouts }));
    } catch (error) {
      log(`check failed: ${String(error?.message ?? error).slice(0, 200)}`);
    }
  }, intervalMs);
}
