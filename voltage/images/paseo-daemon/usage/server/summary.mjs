import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { promisify } from "node:util";
import { recorded } from "./ledger.mjs";
import { SHARED_GRANT, loginGroups, loginLabel, providerIdFor, readWorkAccounts, workAccountsFile } from "./work-accounts.mjs";

const brands = { codex: "ChatGPT", claude: "Claude", gemini: "Gemini" };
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
  return JSON.parse(stdout).tokens;
}

export function summary(rows, accounts, worker, env) {
  const details = [];
  const totals = [worker];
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
    const profile = provider !== "gemini" && Boolean(profileToken ||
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
  details.push({ id: "workers", label: "Workers · Unattributed", value: format(worker) });
  const total = format(sum(totals));
  details.unshift({ id: "total", label: "Recorded AI tokens · 24h", value: total });
  details.push({ id: "coverage", label: "Partial coverage", value: "Local hosted turns + up to 128 worker transcript parts" });
  return { status: "available", planLabel: total + " · Last 24h · Partial", windows: [], balances: [], details };
}

export function createRecordedSource({ env = process.env, readWorkers = workers,
  readAccounts = () => readWorkAccounts(workAccountsFile(env)), readRows = recorded } = {}) {
  return {
    id: "buzz-hosted-tokens", label: "Recorded AI tokens · 24h",
    async discover(scope) {
      return scope.kind === "global" ? [{ key: "day", input: {} }] : [];
    },
    async fetch() {
      const [local, work, remote] = await Promise.allSettled([
        Promise.resolve().then(() => readRows(env, Date.now())), readAccounts(), readWorkers(env),
      ]);
      const report = summary(local.value ?? [], work.value ?? [], remote.value, env);
      for (const [id, result] of [["Hosted", local], ["Accounts", work], ["Workers", remote]]) {
        if (result.status === "rejected") report.details.push({ id, label: id, value: "Unavailable" });
      }
      return report;
    },
  };
}
