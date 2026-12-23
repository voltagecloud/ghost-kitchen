// Query the supported Codex app-server protocol. Never open login stores or
// forward a provider launch/environment to a child or to the client.
import { spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  loginGroups, loginLabel, isSharedCodexLaunch, launchedAccount, LAUNCHER, NODE, readBounded, readWorkAccounts,
  SHARED_GRANT, SHARED_LAUNCHER, workAccountsFile,
} from "./work-accounts.mjs";

const MAX_SHARED_GRANT_BYTES = 32 * 1024;
const unavailable = () => ({ status: "unavailable", problem: {
  kind: "no_quota", detail: "Codex did not report quota windows or a credit balance for this hosted account.",
} });
const finite = (value) => typeof value === "number" && Number.isFinite(value);
// Codex 0.177.4 RateLimitReachedType values (unchanged since 0.169.0); unknown values are not shown.
const reached = {
  rate_limit_reached: "Usage limit reached",
  workspace_owner_credits_depleted: "Workspace credits used up",
  workspace_member_credits_depleted: "Member credits used up",
  workspace_owner_usage_limit_reached: "Workspace usage limit reached",
  workspace_member_usage_limit_reached: "Member usage limit reached",
};

/** A bounded, read-only protocol conversation; no turns, logins or config writes. */
export function readRateLimits({
  spawnProcess = spawn,
  timeoutMs = 15000,
  env = process.env,
  command = "/usr/local/bin/codex",
  args = ["app-server"],
  gracefulStop = false,
  killGraceMs = 2000,
  includeAccessToken = true,
} = {}) {
  return new Promise((resolve, reject) => {
    // Preserve the existing native login and home/account scope. An explicit
    // allowlist excludes other providers, daemon secrets and loader overrides.
    const childEnv = {};
    const allowlist = includeAccessToken
      ? ["CODEX_ACCESS_TOKEN", "HOME", "CODEX_HOME", "PATH", "LANG", "LC_ALL", "TZ", "TMPDIR"]
      : ["HOME", "CODEX_HOME", "PATH", "LANG", "LC_ALL", "TZ", "TMPDIR"];
    for (const key of allowlist) {
      if (typeof env[key] === "string") childEnv[key] = env[key];
    }
    // The managed image pins this binary; no credential argument or new store.
    const child = spawnProcess(command, args, {
      stdio: ["pipe", "pipe", "ignore"],
      env: childEnv,
    });
    let buffer = "", bytes = 0, settled = false, closing = false;
    const settle = (error, value) => {
      if (settled) return;
      settled = true;
      if (error) reject(new Error(error));
      else resolve(value);
    };
    const finish = (error, value) => {
      if (closing) return;
      closing = true;
      clearTimeout(timer);
      if (!gracefulStop) {
        child.stdin.destroy();
        child.kill("SIGKILL");
        settle(error, value);
        return;
      }
      if (child.pid === undefined || child.exitCode !== null || child.signalCode !== null) {
        child.stdin.destroy();
        settle(error, value);
        return;
      }
      const killTimer = setTimeout(() => {
        try { child.kill("SIGKILL"); } catch { /* Already exited. */ }
        settle(error, value);
      }, killGraceMs);
      killTimer.unref?.();
      child.once("exit", () => {
        clearTimeout(killTimer);
        settle(error, value);
      });
      let signaled = false;
      try { signaled = child.kill("SIGTERM"); } catch { signaled = false; }
      child.stdin.destroy();
      if (!signaled) {
        clearTimeout(killTimer);
        settle(error, value);
      }
    };
    const timer = setTimeout(() => finish("Hosted Codex usage request timed out."), timeoutMs);
    const send = (message) => child.stdin.write(JSON.stringify(message) + "\n");
    child.on("error", () => finish("Hosted Codex usage process could not start."));
    child.on("exit", () => finish("Hosted Codex usage process exited before replying."));
    child.stdin.on("error", () => finish("Hosted Codex usage connection failed."));
    child.stdout.on("data", (chunk) => {
      if (closing) return;
      bytes += chunk.length;
      if (bytes > 1024 * 1024) return finish("Hosted Codex usage response exceeded its size limit.");
      buffer += chunk.toString("utf8");
      let newline;
      while (!closing && (newline = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        let message;
        try { message = JSON.parse(line); }
        catch { return finish("Hosted Codex usage returned invalid protocol data."); }
        if (!message || typeof message !== "object" || Array.isArray(message))
          return finish("Hosted Codex usage returned invalid protocol data.");
        // Never include upstream error text: it may contain private endpoint data.
        if (message.id === 1) {
          if (message.error || !message.result) return finish("Hosted Codex usage initialization failed.");
          send({ method: "initialized", params: {} });
          // A background poll needs only the reset-credit count, not each credit's details.
          send({ id: 2, method: "account/rateLimits/read", params: { excludeResetCreditDetails: true } });
        } else if (message.id === 2) {
          if (message.error) return finish("Hosted Codex could not read quota for this account.");
          finish(null, message.result);
        }
      }
    });
    send({ id: 1, method: "initialize", params: {
      clientInfo: { name: "buzz_hosted_usage", version: "1.0.0" },
    } });
  });
}

/** Preserve measured quota units. Missing numbers never become zero. */
export function quotaReport(result) {
  const windows = [], balances = [], details = [];
  const buckets = new Map(Object.entries(result?.rateLimitsByLimitId || {}));
  const top = result?.rateLimits;
  if (top && typeof top === "object") {
    const id = top.limitId || "codex";
    const mapped = buckets.get(id);
    buckets.set(id, { ...top, ...mapped,
      spendControlReached: top.spendControlReached === true || mapped?.spendControlReached === true,
      primary: mapped?.primary ?? top.primary, secondary: mapped?.secondary ?? top.secondary,
      credits: mapped?.credits || top.credits ? {
        balance: mapped?.credits?.balance ?? top.credits?.balance,
        hasCredits: mapped?.credits?.hasCredits ?? top.credits?.hasCredits,
        unlimited: mapped?.credits?.unlimited ?? top.credits?.unlimited,
      } : undefined, individualLimit: mapped?.individualLimit ?? top.individualLimit,
      rateLimitReachedType: mapped?.rateLimitReachedType ?? top.rateLimitReachedType });
  }
  for (const [id, bucket] of buckets) {
    if (!bucket || typeof bucket !== "object") continue;
    for (const slot of ["primary", "secondary"]) {
      const value = bucket[slot];
      if (!finite(value?.usedPercent) || value.usedPercent < 0) continue;
      const minutes = value.windowDurationMins;
      const duration = finite(minutes) && minutes > 0 ? minutes * 60 : undefined;
      const resetMs = finite(value.resetsAt) ? value.resetsAt * 1000 : NaN;
      windows.push({
        id: `${id}:${slot}`, label: `${id === "codex" && !bucket.limitName ? "" : (bucket.limitName || id) + " "}${minutes === 300 ? "Session" : minutes === 10080 ? "Weekly" : duration ? `${minutes} min` : slot}`,
        summary: id === "codex", usedPct: value.usedPercent,
        remainingPct: Math.max(0, 100 - value.usedPercent),
        ...(duration ? { durationSeconds: duration } : {}),
        resetsAt: Number.isFinite(resetMs) && Math.abs(resetMs) <= 8.64e15 ? new Date(resetMs).toISOString() : null,
      });
    }
    const spend = bucket.individualLimit;
    if (spend?.limit !== "unlimited" && finite(spend?.remainingPercent) && spend.remainingPercent >= 0 && spend.remainingPercent <= 100) {
      const reset = finite(spend.resetsAt) ? spend.resetsAt * 1000 : NaN;
      windows.push({ id: `${id}:individual`, label: "Individual spend limit", usedPct: 100 - spend.remainingPercent,
        remainingPct: spend.remainingPercent, resetsAt: Number.isFinite(reset) && Math.abs(reset) <= 8.64e15 ? new Date(reset).toISOString() : null });
    }
    // SpendControlLimitSnapshot carries no unit: never label its amounts as workspace credits.
    const credits = bucket.credits;
    const balance = credits?.balance;
    const remaining = typeof balance === "string" && balance.trim() ? Number(balance) : balance;
    const measured = finite(remaining) && remaining >= 0;
    if (!measured && (typeof credits?.hasCredits === "boolean" || typeof credits?.unlimited === "boolean")) {
      details.push({ id: `${id}:credit-availability`, label: `${bucket.limitName || id} credits`,
        value: credits.unlimited === true ? "Unlimited" : credits.hasCredits === true ? "Available" : credits.hasCredits === false ? "None" : "Availability not reported" });
    }
    if (Object.hasOwn(reached, bucket.rateLimitReachedType ?? "")) {
      details.push({ id: `${id}:limit-reached`, label: `${bucket.limitName || id} limit`, value: reached[bucket.rateLimitReachedType] });
    } else if (bucket.spendControlReached === true) {
      details.push({ id: `${id}:limit-reached`, label: `${bucket.limitName || id} limit`, value: "Spend limit reached" });
    }
    if (measured) balances.push({
      id: `${id}:credits`, label: `${bucket.limitName || id} credits`, unit: "credits", remaining,
    });
  }
  // Ordinary usage can be denied even with unused windows and paid credits.
  if (result?.ordinaryUsageAllowed === false && !details.some(item => item.id.endsWith(":limit-reached"))) {
    details.push({ id: "codex:limit-reached", label: "Codex limit", value: "Ordinary usage unavailable" });
  }
  // Usage limit resets are a separate grant from the credit balance: report a count, never credits.
  const resets = result?.rateLimitResetCredits?.availableCount;
  const resetCount = typeof resets === "string" && /^\d+$/.test(resets) ? Number(resets) : resets;
  if (Number.isSafeInteger(resetCount) && resetCount >= 0) {
    details.push({ id: "usage-limit-resets", label: "Usage limit resets", value: `${resetCount} available` });
  }
  if (!windows.length && !balances.length && !details.length) return unavailable();
  return { status: "available", windows, balances, ...(details.length ? { details } : {}) };
}

/**
 * Only the managed daemon's unchanged access-token launch, its shared ChatGPT
 * login launcher, or a hosted work account owns a report. `readAccounts`
 * resolves the validated work accounts; each account's token and the shared
 * grant are read at each fetch.
 */
export function createHostedUsageSource({
  env = process.env,
  read = readRateLimits,
  readShared = ({ env: sharedEnv } = {}) => readRateLimits({
    env: sharedEnv,
    command: NODE,
    args: [SHARED_LAUNCHER, "app-server"],
    gracefulStop: true,
    // Exceed shared-login.mjs supervise() KILL_GRACE_MS (5s) + group drain (1s)
    // so shared-login.mjs always cleans up its ephemeral CODEX_HOME directory.
    killGraceMs: 7500,
    includeAccessToken: false,
  }),
  readWorkGrant = ({ id, env: workEnv } = {}) => readRateLimits({
    env: workEnv,
    command: NODE,
    args: [LAUNCHER, id, "codex", "app-server"],
    gracefulStop: true,
    killGraceMs: 7500,
    includeAccessToken: false,
  }),
  epoch = randomUUID(),
  readAccounts = () => readWorkAccounts(workAccountsFile(env)),
  readSharedGrant = () => readBounded(SHARED_GRANT, MAX_SHARED_GRANT_BYTES),
} = {}) {
  // Environment logins are immutable for this plugin process. A fresh instance
  // gets a fresh account key, so an account replacement cannot reuse old quota.
  const account = `hosted-codex-${epoch}`;
  const sharedPrefix = `shared-codex-${epoch}-`;
  const workKey = (id) => `work-${id}-${epoch}`;
  const currentSharedKey = async () => {
    const text = await readSharedGrant();
    if (typeof text !== "string" || !text.trim()) return null;
    const digest = createHash("sha256").update(epoch).update("\0").update(text).digest("hex").slice(0, 24);
    return `${sharedPrefix}${digest}`;
  };
  const safeSharedKey = async () => {
    try { return await currentSharedKey(); } catch { return null; }
  };
  const safeReadAccounts = async () => {
    try { return await readAccounts(); } catch { return []; }
  };
  const foreign = (e) => [
    "CODEX_API_KEY", "OPENAI_API_KEY", "OPENAI_BASE_URL",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE", "CODEX_CA_CERTIFICATE", "CODEX_CONFIG",
  ].some((k) => Boolean(e?.[k]));
  const matches = (scope) => {
    if (!env.CODEX_ACCESS_TOKEN || foreign(env)) return false;
    if (scope.kind === "session" && scope.provider !== "codex") return false;
    const launch = scope.launch;
    if (!launch || launch.command !== "codex" || !Array.isArray(launch.args) || launch.args.length !== 0) return false;
    const effective = launch.env;
    return Boolean(effective) && effective.CODEX_ACCESS_TOKEN === env.CODEX_ACCESS_TOKEN &&
      !foreign(effective) && effective.HOME === env.HOME && effective.CODEX_HOME === env.CODEX_HOME;
  };
  const matchesShared = (scope) => {
    if (foreign(env)) return false;
    if (scope.kind === "session" && scope.provider !== "codex") return false;
    const launch = scope.launch;
    if (!isSharedCodexLaunch(launch)) return false;
    const effective = launch.env;
    return Boolean(effective) &&
      !effective.CODEX_ACCESS_TOKEN && !foreign(effective) &&
      effective.HOME === env.HOME && effective.CODEX_HOME === env.CODEX_HOME;
  };
  // A work account session: the account launcher, with the daemon's home and
  // no API key or endpoint override.
  const workAccount = (scope) => {
    if (scope.kind === "session" && scope.provider !== "codex") return null;
    const effective = scope.launch?.env;
    if (!effective || foreign(effective) ||
        effective.HOME !== env.HOME || effective.CODEX_HOME !== env.CODEX_HOME) return null;
    return launchedAccount(scope.launch, "codex");
  };
  const workEntry = (entry) => ({
    key: workKey(entry.id),
    label: `ChatGPT · ${loginLabel({ work: [entry] })}`,
    harness: "Codex",
    provider: "codex",
    input: { account: workKey(entry.id) },
  });
  const failed = { status: "error", error: "Hosted Codex quota could not be read. Retry Refresh; check the account’s access if it persists." };
  return {
    id: "buzz-hosted-codex", label: "Hosted ChatGPT", provider: "codex", providers: ["codex"],
    async discover(scope) {
      if (scope.kind === "global") {
        const results = [];
        if (matches(scope)) {
          results.push({ key: account, label: "ChatGPT · Profile", harness: "Codex", provider: "codex", input: { account } });
        } else if (matchesShared(scope)) {
          const sharedKey = await safeSharedKey();
          if (sharedKey) results.push({ key: sharedKey, label: "ChatGPT · Profile", harness: "Codex", provider: "codex", input: { account: sharedKey } });
        }
        const groups = loginGroups("codex", await safeReadAccounts(), results.length > 0, results[0]?.key === account ? env.CODEX_ACCESS_TOKEN : null);
        return groups.map(group => ({
          ...(group.profile ? results[0] : workEntry(group.work[0])),
          label: "ChatGPT · " + loginLabel(group),
        }));
      }
      if (scope.kind !== "session") return [];
      if (matches(scope)) return [{ key: account, label: "ChatGPT · Profile", harness: "Codex", provider: "codex", input: { account } }];
      if (matchesShared(scope)) {
        const sharedKey = await safeSharedKey();
        return sharedKey ? [{ key: sharedKey, label: "ChatGPT · Profile", harness: "Codex", provider: "codex", input: { account: sharedKey } }] : [];
      }
      const id = workAccount(scope);
      if (!id) return [];
      const found = (await safeReadAccounts()).find((entry) => entry.id === id && entry.provider === "codex");
      return found ? [workEntry(found)] : [];
    },
    async fetch(input) {
      if (input?.account === account) {
        if (!env.CODEX_ACCESS_TOKEN || foreign(env)) return unavailable();
        try { return quotaReport(await read({ env })); } catch { return failed; }
      }
      if (typeof input?.account === "string" && input.account.startsWith(sharedPrefix)) {
        if (foreign(env)) return unavailable();
        let current;
        try { current = await currentSharedKey(); } catch { return failed; }
        if (!current || current !== input.account) return unavailable();
        let result;
        try { result = await readShared({ env }); } catch { return failed; }
        // Re-verify the grant after fetch so a mid-poll account swap cannot
        // cache the replacement account's quota under the old report key.
        let after;
        try { after = await currentSharedKey(); } catch { return failed; }
        if (!after || after !== input.account) return unavailable();
        return quotaReport(result);
      }
      let found;
      try { found = (await readAccounts()).find((entry) => entry.provider === "codex" && workKey(entry.id) === input?.account); }
      catch { return failed; }
      if (!found) return unavailable();
      if (found.grant) {
        try { return quotaReport(await readWorkGrant({ id: found.id, env })); } catch { return failed; }
      }
      // Only this account's token replaces the profile token; the child's
      // environment allowlist drops everything else.
      try { return quotaReport(await read({ env: { ...env, CODEX_ACCESS_TOKEN: found.token } })); } catch { return failed; }
    },
  };
}
