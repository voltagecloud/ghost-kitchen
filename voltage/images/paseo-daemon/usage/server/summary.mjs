import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { promisify } from "node:util";
import { coverageGap, pendingTurns, recorded } from "./ledger.mjs";
import { SHARED_GRANT, loginGroups, loginLabel, providerIdFor, readWorkAccounts, workAccountsFile } from "./work-accounts.mjs";

const brands = { codex: "ChatGPT", claude: "Claude", gemini: "Gemini", grok: "Grok" };
const measured = n => Number.isSafeInteger(n) && n >= 0;
const format = n => measured(n) ? n.toLocaleString("en-US") : "Not recorded";
function sum(values) {
  const counts = values.filter(measured);
  return counts.length ? counts.reduce((a, b) => a + b) : null;
}

async function workers(env) {
  if (!/^[0-9a-f]{64}$/.test(env.BUZZ_PASEO_OWNER ?? "")) return null;
  const { stdout } = await promisify(execFile)("/usr/local/bin/ghost-kitchen",
    ["paseo", "recorded-usage", "--owner", env.BUZZ_PASEO_OWNER], {
      timeout: 8000, maxBuffer: 16384,
      env: { HOME: env.HOME, BUZZ_RELAY_URL: env.BUZZ_RELAY_URL, BUZZ_PRIVATE_KEY: env.BUZZ_PRIVATE_KEY },
    });
  const report = JSON.parse(stdout);
  return { tokens: report.tokens, truncated: report.truncated === true };
}

const busy = error => [5, 6].includes(error?.errcode) || /database (table )?is (locked|busy)/i.test(String(error?.message));
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
/** Read the local ledger, retrying a few times while a writer holds the database. */
export async function readLocal(readRows, env, { attempts = 4, delayMs = 100, wait = sleep, now = Date.now } = {}) {
  for (let attempt = 1; ; attempt++) {
    try { return await readRows(env, now()); }
    catch (error) {
      if (!busy(error) || attempt >= Math.max(1, Math.trunc(attempts))) throw error;
      await wait(delayMs * attempt);
    }
  }
}

/**
 * Coalesce and briefly cache the worker CLI. A refresh storm makes one call per
 * owner per `ttlMs`; concurrent calls share one. Failures are never cached.
 */
export function cachedWorkers(read, { ttlMs = 30000, now = Date.now } = {}) {
  const entries = new Map();
  return env => {
    const owner = String(env.BUZZ_PASEO_OWNER ?? "");
    const hit = entries.get(owner);
    if (hit && (hit.pending || now() - hit.at < ttlMs)) return hit.promise;
    const entry = { pending: true, at: 0, promise: null };
    entry.promise = Promise.resolve().then(() => read(env)).then(
      value => { entry.pending = false; entry.at = now(); return value; },
      error => { if (entries.get(owner) === entry) entries.delete(owner); throw error; });
    entries.set(owner, entry);
    return entry.promise;
  };
}

export function summary(rows, accounts, remote, env, pending = 0, gap = null) {
  // The worker count is a number (older callers), or the CLI's counts and whether it hit its part cap.
  const worker = remote !== null && typeof remote === "object" ? remote.tokens : remote;
  const truncated = remote !== null && typeof remote === "object" && remote.truncated === true;
  const details = [];
  // The headline is hosted turns only. A worker transcript can describe a turn the
  // local ledger also holds, and nothing proves the two disjoint, so workers stay apart.
  const totals = [];
  for (const [provider, brand] of Object.entries(brands)) {
    const entries = rows.filter(row => row.provider === provider);
    const subtotal = sum(entries.map(row => row.tokens));
    totals.push(subtotal);
    details.push({ id: provider, label: brand, value: format(subtotal) });
    const remaining = new Map(entries.map(row => [row.account, row.tokens]));
    const take = key => {
      const value = remaining.get(key);
      remaining.delete(key);
      return value;
    };
    const profileToken = provider === "codex" ? env.CODEX_ACCESS_TOKEN : env.CLAUDE_CODE_OAUTH_TOKEN;
    const profile = provider !== "gemini" && provider !== "grok" && Boolean(profileToken ||
      remaining.has("profile-" + env.BUZZ_USAGE_EPOCH) || (provider === "codex" && existsSync(SHARED_GRANT)));
    for (const group of loginGroups(provider, accounts, profile, profileToken)) {
      const ids = group.work.map(a => providerIdFor(a.id));
      if (group.profile) ids.unshift("profile-" + env.BUZZ_USAGE_EPOCH);
      details.push({ id: group.profile ? provider + "-profile" : ids[0],
        label: brand + " · " + loginLabel(group), value: format(sum(ids.map(take))) });
    }
    if (remaining.size) details.push({ id: provider + "-other", label: brand + " · Unattributed",
      value: format(sum([...remaining.values()])) });
  }
  details.push({ id: "workers", label: "Workers · Unattributed · Not in total",
    value: truncated ? (measured(worker) ? "At least " + format(worker) : "Not recorded") + " · Possibly truncated" : format(worker) });
  const total = format(sum(totals));
  // A write the ledger could not make yet is queued for recovery. Say so: the total is then a lower bound.
  if (pending > 0) details.push({ id: "pending", label: "Recovery pending",
    value: `${pending} recorded ${pending === 1 ? "turn" : "turns"} not counted yet` });
  // A turn the ledger could not keep at all (queue full or unwritable) is gone: the total stays a lower bound until its time leaves the 24h window.
  if (gap) details.push({ id: "incomplete", label: "Incomplete coverage",
    value: "Some hosted turns could not be recorded; the total is a lower bound until " + new Date(gap.to + 86400000).toISOString() });
  details.unshift({ id: "total", label: "Recorded AI tokens · 24h", value: total });
  details.push({ id: "coverage", label: "Partial coverage", value: "Total: local hosted turns only. Workers: up to 128 transcript parts, may overlap hosted turns" });
  return { status: "available", planLabel: total + " · Last 24h · Partial" + (pending > 0 ? " · Recovery pending" : "") + (gap ? " · Incomplete coverage" : ""), windows: [], balances: [], details };
}

export function createRecordedSource({ env = process.env, readWorkers = workers,
  readAccounts = () => readWorkAccounts(workAccountsFile(env)), readRows = recorded, readPending = pendingTurns, readGap = coverageGap, workerCacheMs = 30000, snapshotAttempts = 3 } = {}) {
  const readCached = cachedWorkers(readWorkers, { ttlMs: workerCacheMs });
  return {
    id: "buzz-hosted-tokens", label: "Recorded AI tokens · 24h",
    async discover(scope) {
      return scope.kind === "global" ? [{ key: "day", input: {} }] : [];
    },
    async fetch() {
      // The pending count and the rows must describe the same moment. Read the count before and after
      // the rows (a drain in between would leave stale totals with no warning) and retry until they
      // agree; if a drain keeps interleaving, report the larger count rather than a clean total.
      const snapshot = async () => {
        let before = 0, after = 0, known = true, rows;
        for (let attempt = 1; ; attempt++) {
          try { before = readPending(env); } catch { known = false; before = after = 0; }
          rows = await readLocal(readRows, env);
          if (!known) break;
          try { after = readPending(env); } catch { known = false; break; }
          if (before === after || attempt >= Math.max(1, snapshotAttempts)) break;
        }
        return { rows, pending: Math.max(before, after), pendingKnown: known };
      };
      const [local, work, remote] = await Promise.allSettled([snapshot(), readAccounts(), readCached(env)]);
      const { rows = [], pending = 0, pendingKnown = true } = local.value ?? {};
      let gap = null, gapKnown = true;
      try { gap = readGap(env); } catch { gapKnown = false; }
      const report = summary(rows, work.value ?? [], remote.value, env, pending, gap);
      if (!pendingKnown) report.details.push({ id: "Pending", label: "Recovery queue", value: "Unavailable" });
      if (!gapKnown) report.details.push({ id: "Coverage", label: "Coverage", value: "Unavailable" });
      for (const [id, result] of [["Hosted", local], ["Accounts", work], ["Workers", remote]]) {
        if (result.status === "rejected") report.details.push({ id, label: id, value: "Unavailable" });
      }
      return report;
    },
  };
}
