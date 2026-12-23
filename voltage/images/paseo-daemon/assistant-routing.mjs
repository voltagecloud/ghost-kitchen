// The router runs only in the owner's daemon. Paseo still creates, persists
// and resumes a native session. No credential or usage report enters a label.
import { createHash, randomUUID } from "node:crypto";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { ASSISTANT_PROVIDER, personalAssistantProviders } from "./channels/shared/threads.mjs";
import { run } from "./channels/server/activity.mjs";
import { createHostedClaudeUsageSource } from "./usage/server/claude.mjs";
import { createHostedUsageSource } from "./usage/server/usage.mjs";
import {
  isSharedCodexLaunch, launchedAccount, providerIdFor, readWorkAccounts, workAccountsFile,
} from "./usage/server/work-accounts.mjs";

const PIN = "buzz.assistant";
const key = /^[a-f0-9]{64}$/;
const unavailable = () => new Error("Could not verify Personal Assistant subscriptions. Refresh accounts and retry.");

// Same gateway read as hosted Setup. BUZZ_MANAGER_PUBKEY in the daemon
// names a chat agent, so never use it to address the Sandbox manager.
export async function readRoster(env, execute = run, request = fetch) {
  if (!key.test(env.BUZZ_PASEO_OWNER) || !env.BUZZ_PRIVATE_KEY || env.BUZZ_AUTH_TAG || !env.BUZZ_RELAY_URL) throw unavailable();
  let manager = env.BUZZ_SANDBOX_MANAGER_PUBKEY;
  if (!manager) {
    const url = new URL(env.BUZZ_RELAY_URL);
    url.protocol = url.protocol === "ws:" ? "http:" : "https:";
    const response = await request(url, { headers: { Accept: "application/nostr+json" },
      redirect: "error", signal: AbortSignal.timeout(10_000) });
    if (response.ok) manager = (await response.json()).sandbox_manager;
  }
  if (!key.test(manager)) throw unavailable();
  const result = await execute("buzz", ["--format", "json", "paseo", "work-accounts", "roster"],
    30_000, undefined, undefined, { BUZZ_MANAGER_PUBKEY: manager });
  if (result.code !== 0) throw unavailable();
  return JSON.parse(result.stdout);
}

// Match auto_routing::auto_pool. Only a profile-only installation can use
// profile credentials. An exhausted, empty or undelivered pool fails closed.
function tiersFor({ roster, providers, mounted, owner }, now) {
  if (!key.test(owner) || roster?.enabled !== true || roster.marks_unavailable ||
      !Array.isArray(roster.accounts) || !Array.isArray(roster.pool?.tiers)) throw unavailable();
  const enabled = new Set(personalAssistantProviders(providers));
  const ids = roster.pool.tiers;
  if (!ids.length && !roster.accounts.length && !mounted.length) {
    return ["claude", "codex"].filter(id => enabled.has(id)).map(provider => [{ provider, kind: provider }]);
  }
  const accounts = new Map(roster.accounts.map(account => [account.id, account]));
  const delivered = new Map(mounted.map(account => [account.id, account]));
  return (ids.length ? ids : [[...accounts.keys()]]).map(tier => tier.flatMap(id => {
    const account = accounts.get(id);
    const login = delivered.get(id);
    if (account?.status !== "ready" || account.cleanup_pending || account.needs_signin ||
        (account.token_expires_at != null && account.token_expires_at * 1000 <= now) ||
        !login || login.provider !== account.provider || (login.token && !account.token)) return [];
    const provider = providerIdFor(id);
    if (!enabled.has(provider)) return [];
    const [command, ...args] = providers[provider].command ?? [];
    if (launchedAccount({ command, args }, login.provider) !== id) return [];
    return [{ provider, kind: login.provider, reset: account.exhausted_until * 1000 }];
  }));
}

// A depleted subscription window is a stop even when paid credits exist.
// As in the manager, unreported windows do not imply exhaustion. A window
// whose reset passed is no longer a reason to block the account.
export function limit(report, now) {
  if (report?.problem?.kind === "rejected") return Infinity;
  if (report?.status !== "available") return null;
  let reset = null;
  for (const window of report.windows ?? []) {
    if (!(window.remainingPct === 0 || window.usedPct >= 100)) continue;
    const at = Date.parse(window.resetsAt);
    if (at <= now) continue;
    reset = Math.max(reset ?? 0, Number.isFinite(at) ? at : Infinity);
  }
  if (reset === null && report.details?.some(item => item.id.endsWith(":limit-reached"))) return Infinity;
  return reset;
}

// Reuse the installed subscription collectors, including brokered Codex
// and Claude's rate-limit backoff. Gemini uses the manager marks alone.
function usageReader(env) {
  const sources = { claude: createHostedClaudeUsageSource({ env }), codex: createHostedUsageSource({ env }) };
  return async ({ provider, kind }, entry) => {
    if (kind === "gemini") return;
    const [command, ...args] = entry.command ?? [kind];
    const launch = { command, args, env: { ...env, ...entry.env } };
    if (provider === kind && entry.command && !(kind === "codex" && isSharedCodexLaunch(launch))) throw unavailable();
    const source = sources[kind];
    const [account] = await source.discover({ kind: "session", provider: kind, launch });
    if (!account) throw unavailable();
    return source.fetch(account.input);
  };
}

async function current(env) {
  const roster = await readRoster(env);
  const config = JSON.parse(await readFile(path.join(env.PASEO_HOME, "config.json"), "utf8"));
  const owner = env.BUZZ_PASEO_OWNER;
  if (config.daemon?.buzzManagedAgentProfiles?.owner !== owner) throw unavailable();
  const mounted = await readWorkAccounts(workAccountsFile(env));
  return { roster, owner, providers: config.agents.providers, mounted };
}

function binding(owner, provider) {
  return createHash("sha256").update(owner + "/" + provider).digest("hex");
}

function spread(seed, count) {
  const digest = createHash("sha256").update("work-spread\nassistant\n" + seed).digest();
  return Number(digest.readBigUInt64BE() % BigInt(count));
}

export function createRouter({ env = process.env, snapshot = () => current(env), usage = usageReader(env), now = Date.now } = {}) {
  // One daemon per owner. Reserve before awaiting a probe and release even
  // when the native adapter refuses or creation is cancelled.
  const pending = new Set();
  async function admit(pin, seed, start) {
    let state, tiers;
    try {
      state = await snapshot();
      tiers = tiersFor(state, now());
    } catch { throw unavailable(); }
    let earliest = Infinity, busy = false;
    for (const tier of tiers) {
      const free = tier.filter(({ provider, reset }) => {
        if (pin && (provider !== pin.provider || pin.binding !== binding(state.owner, provider))) return false;
        if (reset > now()) {
          earliest = Math.min(earliest, reset);
          return false;
        }
        return true;
      });
      while (free.length) {
        const [route] = free.splice(spread(seed, free.length), 1);
        const { provider, kind } = route;
        // A login may be mounted under two aliases. Do not count that
        // as two independent subscriptions when launching concurrently.
        const login = state.mounted.find(account => providerIdFor(account.id) === provider);
        const reservation = binding(state.owner, login?.token ?? provider);
        if (!pin && pending.has(reservation)) { busy = true; continue; }
        if (!pin) pending.add(reservation);
        try {
          let report;
          try { report = await usage(route, state.providers[provider]); }
          catch { throw unavailable(); }
          const reset = limit(report, now());
          if (reset !== null) {
            earliest = Math.min(earliest, reset);
            continue;
          }
          const policy = state.roster.model_policy;
          const target = policy?.levels[policy.default_level]?.[kind];
          return await start({ provider, model: target?.model, thinkingOptionId: target?.effort }, binding(state.owner, provider));
        } finally {
          if (!pin) pending.delete(reservation);
        }
      }
    }
    if (busy) throw new Error("Personal Assistant subscriptions are busy. Retry shortly.");
    if (Number.isFinite(earliest) && earliest <= 8.64e15) {
      throw new Error("Personal Assistant quota exhausted. Earliest reset " + new Date(earliest).toISOString());
    }
    throw new Error(pin ? "This chat's subscription is unavailable. Start a new Personal Assistant chat." :
      "No eligible Personal Assistant subscription. Check account status and limits.");
  }

  return {
    async create(input, launch) {
      const requested = input.kind === "session" ? input.config.provider : input.provider?.split("/")[0];
      if (requested !== ASSISTANT_PROVIDER) return launch(input);
      return admit(null, input.agentId ?? randomUUID(), async (route, pin) => {
        // Never carry another adapter's mode, model, feature values or
        // environment into the selected native harness. Preserve tool policy.
        const config = { ...input.config, ...route, providerOptions: undefined, featureValues: undefined, modeId: undefined };
        return launch({ ...input, provider: route.provider, config, mode: undefined, thinking: undefined,
          providerOptions: undefined, env: undefined, labels: { ...input.labels, [PIN]: pin } });
      });
    },
    async checkTurn(agent) {
      const pin = agent.labels?.[PIN];
      if (pin === undefined) return;
      // Never change a running session's native provider in place.
      await admit({ provider: agent.provider, binding: pin }, agent.id, () => undefined);
    },
  };
}

export const assistantRouter = createRouter();
