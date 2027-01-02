// The router runs only in the owner's daemon. Paseo still creates, persists
// and resumes a native session. No credential or usage report enters a label.
import { createHash, randomUUID } from "node:crypto";
import { readFile } from "node:fs/promises";
import path from "node:path";
import {
  buildContinuationContext, clearHandoff, clearPendingPermissions, handoffBinding,
  refreshSubmissionCheck, readHandoff, recoverHandoff, snapshotPendingPermissions,
  stageSessionSubscription, wrapSessionWithContext, writeHandoff,
} from "./assistant-continuation.mjs";
import { ASSISTANT_PROVIDER, personalAssistantProviders } from "./channels/shared/threads.mjs";
import { run } from "./channels/server/activity.mjs";
import { createHostedClaudeUsageSource } from "./usage/server/claude.mjs";
import { createHostedUsageSource } from "./usage/server/usage.mjs";
import {
  isSharedCodexLaunch, isWorkAccountProviderId, launchedAccount, providerIdFor, readWorkAccounts,
  sameWorkAccountCredential, workAccountsFile,
} from "./usage/server/work-accounts.mjs";

export const PIN = "buzz.assistant";
const key = /^[a-f0-9]{64}$/;
const unavailable = () => new Error("Could not verify Personal Assistant subscriptions. Refresh accounts and retry.");
const pinUnavailable = () => new Error("This chat's subscription is unavailable. Start a new Personal Assistant chat.");
const credentialsRejected = () =>
  new Error("This chat's subscription credentials were rejected. Reconnect the account or start a new Personal Assistant chat.");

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

const PRIVATE_DEFAULT_PROVIDERS = new Set(["claude", "codex", "gemini"]);
const ASSISTANT_CLEARED_TIERS = new Set(["private", "confidential"]);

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
    const effectiveTier = account?.max_data_tier !== undefined
      ? account.max_data_tier
      : (PRIVATE_DEFAULT_PROVIDERS.has(account?.provider) ? "private" : "public");
    if (account?.status !== "ready" || account.cleanup_pending || account.needs_signin ||
        (account.token_expires_at != null && account.token_expires_at * 1000 <= now) ||
        !ASSISTANT_CLEARED_TIERS.has(effectiveTier) ||
        !login || login.provider !== account.provider || (login.token && !account.token)) return [];
    const provider = providerIdFor(id);
    if (!enabled.has(provider)) return [];
    const [command, ...args] = providers[provider].command ?? [];
    if (launchedAccount({ command, args }, login.provider) !== id) return [];
    return [{ provider, kind: login.provider, reset: account.exhausted_until * 1000 }];
  }));
}

/**
 * Classify a usage report without conflating credential rejection with quota
 * exhaustion. Only genuine depleted windows (with future or unknown reset) or
 * explicit `:limit-reached` details count as confirmed subscription exhaustion.
 * Unreported windows, network errors, and `no_quota` never imply exhaustion.
 */
export function usageStatus(report, now) {
  if (report?.problem?.kind === "rejected") return { kind: "rejected" };
  if (report?.status !== "available") return { kind: "ok" };
  let reset = null;
  for (const window of report.windows ?? []) {
    if (!(window.remainingPct === 0 || window.usedPct >= 100)) continue;
    const at = Date.parse(window.resetsAt);
    if (at <= now) continue;
    reset = Math.max(reset ?? 0, Number.isFinite(at) ? at : Infinity);
  }
  if (reset === null && report.details?.some(item => typeof item?.id === "string" && item.id.endsWith(":limit-reached"))) {
    reset = Infinity;
  }
  return reset !== null ? { kind: "exhausted", reset } : { kind: "ok" };
}

// A depleted subscription window is a stop even when paid credits exist.
// Rejected credentials are authentication failures, never quota limits.
export function limit(report, now) {
  const status = usageStatus(report, now);
  return status.kind === "exhausted" ? status.reset : null;
}

// Reuse the installed subscription collectors, including brokered Codex
// and Claude's rate-limit backoff. Gemini and Grok use the manager marks alone.
function usageReader(env) {
  const sources = { claude: createHostedClaudeUsageSource({ env }), codex: createHostedUsageSource({ env }) };
  return async ({ provider, kind }, entry) => {
    if (kind === "gemini" || kind === "grok") return;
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
  return handoffBinding(owner, provider);
}

function spread(seed, count) {
  const digest = createHash("sha256").update("work-spread\nassistant\n" + seed).digest();
  return Number(digest.readBigUInt64BE() % BigInt(count));
}

function mountedSecrets(mounted = []) {
  const secrets = [];
  for (const entry of mounted) {
    if (typeof entry?.token === "string" && entry.token.length >= 6) secrets.push(entry.token);
    if (typeof entry?.grant?.refresh_token === "string" && entry.grant.refresh_token.length >= 6) {
      secrets.push(entry.grant.refresh_token);
    }
    if (typeof entry?.login === "string" && entry.login.length >= 6) secrets.push(entry.login);
  }
  return secrets;
}

function modelTarget(roster, kind) {
  const policy = roster?.model_policy;
  return policy?.levels?.[policy.default_level]?.[kind];
}

function quotaExhaustedError(earliest) {
  if (Number.isFinite(earliest) && earliest <= 8.64e15) {
    return new Error("Personal Assistant quota exhausted. Earliest reset " + new Date(earliest).toISOString());
  }
  return new Error("Personal Assistant quota exhausted and no other eligible subscription is available. Retry after reset or add an account.");
}

// A turn is already pending, so we cannot use the idle-only provider switch.
// Keep the existing agent registered and use the manager's normal launch path.
// Persist the new binding through AgentStorage before retiring the old session.
async function replaceSession(manager, agent, config, labels, {
  stage, validate, checkCanceled, onPersistAttempt, onPersistCommitted, onPersistUncertain,
}) {
  if (!manager.registry || agent.internal) throw new Error("Agent storage unavailable");
  const { id, session: oldSession, unsubscribeSession: unsubscribeOld } = agent;
  const policies = manager.paseoToolPolicies;
  const oldPolicy = policies.get(id);
  const hadToken = manager.mcpTokenRegistry?.get(id);
  await manager.launchAgent(id, async () => {
    manager.requireEnabledProvider(config.provider);
    const client = await manager.requireAvailableClient({ provider: config.provider });
    const { storedConfig, launchConfig, paseoToolPolicy } = await manager.prepareSessionConfig(config);
    let session, unsubscribeSession;
    let persistedAttempt = false;
    let committed = false;
    try {
      policies.set(id, paseoToolPolicy);
      const { launchContext, paseoToolsDelivery } = await manager.buildLaunchContext(
        id, client, storedConfig, paseoToolPolicy, undefined, {
          reason: "create", purpose: "interactive", workspaceId: agent.workspaceId ?? null,
          title: agent.title, background: agent.background, labels, metadata: agent.metadata,
          approveProjectResources: true, internal: false,
        },
      );
      const providerConfig = manager.resolveProviderLaunchConfig(launchConfig, launchContext, paseoToolsDelivery);
      const effectiveOptions = manager.launchOptionsFor({ client, own: storedConfig.providerOptions });
      checkCanceled();
      const opened = await client.createSession(providerConfig, launchContext);
      // The manager closes an unsupported session itself.
      await manager.requireExternalMcpSupport(opened, providerConfig, launchContext);
      session = opened;
      checkCanceled();
      const persistence = manager.normalizeAssistantPersistence(session.describePersistence(), storedConfig);
      if (persistence !== null && (typeof persistence.provider !== "string" || !persistence.provider ||
          typeof persistence.sessionId !== "string" || !persistence.sessionId)) {
        throw new Error("Invalid replacement persistence handle");
      }
      unsubscribeSession = stageSessionSubscription(manager, agent, session);
      await stage(session);
      await validate();
      checkCanceled();
      if (agent.session !== oldSession || agent.inFlightPermissionResponses?.size || agent.policyAnsweredPermissions?.size) {
        throw new Error("The active session or a permission response changed during continuation.");
      }
      if (manager.registry.deleting?.has?.(id)) {
        throw new Error("Agent is being deleted; continuation aborted.");
      }

      const update = {
        session, unsubscribeSession, persistence, provider: config.provider, config: storedConfig, labels,
        effectiveOptions, launchEnv: undefined, runtimeInfo: undefined, lastModeId: undefined, lastError: null,
        currentModeId: null, availableModes: [], controls: [], attention: { requiresAttention: false },
      };
      const replacementSnapshot = { ...agent, ...update };
      agent.assistantSwitching = true;
      persistedAttempt = true;
      onPersistAttempt?.(replacementSnapshot);
      await manager.persistSnapshot(replacementSnapshot);
      if (manager.registry.deleting?.has?.(id)) {
        throw new Error("Agent deletion interrupted continuation persistence.");
      }
      if (typeof manager.registry.get === "function") {
        const stored = await manager.registry.get(id);
        const persistenceMatches = persistence === null
          ? (stored?.persistence ?? null) === null
          : stored?.persistence?.provider === persistence.provider &&
            stored?.persistence?.sessionId === persistence.sessionId;
        if (!stored || stored.provider !== config.provider || stored.labels?.[PIN] !== labels[PIN] || !persistenceMatches) {
          throw new Error("Continuation snapshot did not commit to agent storage.");
        }
      }
      committed = true;
      Object.assign(agent, update);
      onPersistCommitted?.();
      try {
        clearPendingPermissions(manager, agent);
      } catch {
        /* Best-effort stale permission cleanup after durable commit. */
      }
    } catch (error) {
      if (!committed) {
        if (persistedAttempt) onPersistUncertain?.();
        if (oldPolicy === undefined) policies.delete(id);
        else policies.set(id, oldPolicy);
        if (!hadToken) manager.mcpTokenRegistry?.revoke(id);
        try { unsubscribeSession?.(); } catch { /* Best-effort cleanup of uncommitted listener. */ }
        try { await Promise.resolve(session?.close?.()).catch(() => {}); } catch { /* Best-effort close. */ }
      }
      throw error;
    } finally {
      delete agent.assistantSwitching;
    }
    manager.pluginSessions?.sessionLaunched(id);
  });
  try { unsubscribeOld?.(); } finally {
    if (oldSession && oldSession !== agent.session) await Promise.resolve(oldSession.close?.()).catch(() => {});
  }
}

function awaitCancelable(promise, isCanceled, signal, createCanceledError) {
  if (isCanceled()) return Promise.reject(createCanceledError());
  return new Promise((resolve, reject) => {
    let done = false;
    const finish = (fn, value) => {
      if (done) return;
      done = true;
      clearInterval(poll);
      signal?.removeEventListener("abort", onAbort);
      fn(value);
    };
    const onAbort = () => finish(reject, createCanceledError());
    signal?.addEventListener("abort", onAbort, { once: true });
    // A flag-only cancellation may be the only event able to release this
    // waiter. Keep the timer referenced until finish clears it on either path.
    const poll = setInterval(() => {
      if (isCanceled()) finish(reject, createCanceledError());
    }, 25);
    promise.then(
      () => finish(resolve, undefined),
      () => finish(resolve, undefined),
    );
  });
}

export function createRouter({
  env = process.env,
  snapshot = () => current(env),
  usage = usageReader(env),
  now = Date.now,
  paseoHome = undefined,
  readHistory = null,
  readRelayThread = null,
  exec = run,
} = {}) {
  // One daemon per owner. Reserve logins before awaiting a probe or session
  // creation and release even when the native adapter refuses or cancels.
  const pending = new Set();
  // Serialize turn admission and continuation per chat id so concurrent turns
  // on one exhausted chat never spawn duplicate replacement sessions.
  const activeChats = new Map();
  // Fence chats while replacement persistence is in flight or uncertain until
  // adoption succeeds or daemon restart reconciles the authoritative binding.
  const activeReplacementSnapshots = new Map();
  const uncertainBindings = new Set();
  const fencedSnapshotTargets = new WeakSet();
  function assertSnapshotAllowed(target) {
    const id = target?.id;
    if (!id) return;
    if (uncertainBindings.has(id)) {
      throw new Error("Continuation binding persistence is uncertain; refusing stale snapshot write.");
    }
    const allowed = activeReplacementSnapshots.get(id);
    if (allowed !== undefined && target !== allowed) {
      throw new Error("Continuation replacement persistence is in progress; refusing stale snapshot write.");
    }
  }
  function ensureSnapshotFence(manager) {
    if (manager && typeof manager.persistSnapshot === "function" && !fencedSnapshotTargets.has(manager)) {
      const origPersist = manager.persistSnapshot.bind(manager);
      manager.persistSnapshot = async function fencedPersistSnapshot(target, ...rest) {
        assertSnapshotAllowed(target);
        return origPersist(target, ...rest);
      };
      fencedSnapshotTargets.add(manager);
    }
    const registry = manager?.registry;
    if (registry && typeof registry.applySnapshot === "function" && !fencedSnapshotTargets.has(registry)) {
      const origApply = registry.applySnapshot.bind(registry);
      registry.applySnapshot = async function fencedApplySnapshot(target, ...rest) {
        assertSnapshotAllowed(target);
        return origApply(target, ...rest);
      };
      fencedSnapshotTargets.add(registry);
    }
  }
  function beginReplacementPersistFence(manager, agentId, replacementSnapshot) {
    if (!agentId) return;
    ensureSnapshotFence(manager);
    activeReplacementSnapshots.set(agentId, replacementSnapshot);
  }
  function releaseReplacementPersistFence(agentId) {
    if (agentId) activeReplacementSnapshots.delete(agentId);
  }
  function fenceUncertainSnapshotWrites(manager, agentId) {
    if (!agentId) return;
    ensureSnapshotFence(manager);
    uncertainBindings.add(agentId);
    activeReplacementSnapshots.delete(agentId);
  }

  const homeDir = () => paseoHome !== undefined ? paseoHome : env?.PASEO_HOME;

  async function serializeChat(agentId, { isCanceled = () => false, signal, createCanceledError }, work) {
    if (!agentId) return work();
    while (activeChats.has(agentId)) {
      await awaitCancelable(activeChats.get(agentId), isCanceled, signal, createCanceledError);
      if (isCanceled()) throw createCanceledError();
    }
    if (isCanceled()) throw createCanceledError();
    const gate = Promise.withResolvers();
    activeChats.set(agentId, gate.promise);
    try {
      return await work();
    } finally {
      if (activeChats.get(agentId) === gate.promise) activeChats.delete(agentId);
      gate.resolve();
    }
  }

  function bindHandoff(session, home, handoff, checkCanceled) {
    const { owner, agentId, handoffId } = handoff;
    // Serialize journal updates with switches, never the native turn itself.
    const recordDelivery = (state, priorUncertain = false) => serializeChat(agentId, {}, async () => {
      const current = await readHandoff(home, owner, agentId);
      if (current?.handoffId !== handoffId || current.stage !== "switched" || current.contextDelivered) {
        if (state === true || state === "cancel") return; // Late completion/cancel must not erase a newer switch.
        throw new Error("Continuation handoff is no longer current.");
      }
      if (state === false) {
        await writeHandoff(home, { ...current, previous: undefined, deliveryUncertain: true });
        return;
      }
      if (state === "cancel") {
        if (current.deliveryUncertain !== priorUncertain) {
          await writeHandoff(home, { ...current, deliveryUncertain: priorUncertain });
        }
        return;
      }
      // A failed unlink must leave an acknowledged record. A failed write
      // leaves uncertainty on disk, but cannot turn native success into a retry.
      await writeHandoff(home, {
        ...current, context: undefined, contextDelivered: true, deliveryUncertain: false,
      });
      await clearHandoff(home, owner, agentId);
    });
    wrapSessionWithContext(session, handoff, home ? async (state, priorUncertain) => {
      if (state === false) return recordDelivery(false);
      if (state === "cancel") {
        try {
          await recordDelivery("cancel", priorUncertain);
        } catch {
          process.emitWarning("Could not restore continuation handoff uncertainty after pre-send cancellation.");
        }
        return;
      }
      try {
        await recordDelivery(true);
      } catch {
        process.emitWarning("Could not finalize an accepted continuation handoff. Recovery will use the last journal state.");
      }
    } : undefined, checkCanceled);
  }

  async function admitNew(seed, start) {
    let state, tiers;
    try {
      state = await snapshot();
      tiers = tiersFor(state, now());
    } catch { throw unavailable(); }
    let earliest = Infinity, sawExhausted = false, busy = false;
    for (const tier of tiers) {
      const free = tier.filter(({ reset }) => {
        if (reset > now()) {
          earliest = Math.min(earliest, reset);
          sawExhausted = true;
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
        if (pending.has(reservation)) { busy = true; continue; }
        pending.add(reservation);
        try {
          let report;
          try { report = await usage(route, state.providers[provider]); }
          catch { throw unavailable(); }
          const status = usageStatus(report, now());
          if (status.kind === "rejected") continue;
          if (status.kind === "exhausted") {
            earliest = Math.min(earliest, status.reset);
            sawExhausted = true;
            continue;
          }
          const target = modelTarget(state.roster, kind);
          return await start({ provider, model: target?.model, thinkingOptionId: target?.effort }, binding(state.owner, provider));
        } finally {
          pending.delete(reservation);
        }
      }
    }
    if (busy) throw new Error("Personal Assistant subscriptions are busy. Retry shortly.");
    if (sawExhausted && Number.isFinite(earliest) && earliest <= 8.64e15) {
      throw new Error("Personal Assistant quota exhausted. Earliest reset " + new Date(earliest).toISOString());
    }
    throw new Error("No eligible Personal Assistant subscription. Check account status and limits.");
  }

  async function prepareTurn(manager, agent, ctx = {}) {
    const pin = agent?.labels?.[PIN];
    if (pin === undefined) return;
    const isCanceled = () => Boolean(ctx?.isCanceled?.() || ctx?.signal?.aborted);
    const createCanceledError = () =>
      typeof ctx?.createCanceledError === "function" ? ctx.createCanceledError() : new Error("Personal Assistant turn start canceled.");
    const checkCanceled = () => { if (isCanceled()) throw createCanceledError(); };

    return serializeChat(agent.id, { isCanceled, signal: ctx?.signal, createCanceledError }, async () => {
      checkCanceled();
      const currentPin = agent?.labels?.[PIN];
      if (currentPin === undefined) return;
      if (uncertainBindings.has(agent.id)) {
        throw new Error("Continuation binding persistence is uncertain; restart the daemon to reconcile from storage.");
      }
      let state, tiers;
      try {
        state = await snapshot();
        tiers = tiersFor(state, now());
      } catch { throw unavailable(); }
      checkCanceled();

      if (currentPin !== binding(state.owner, agent.provider)) throw pinUnavailable();
      const currentRoute = tiers.flat().find(route => route.provider === agent.provider);
      if (!currentRoute) throw pinUnavailable();

      // Revalidate current subscription: distinguish confirmed depletion from
      // rejected credentials, revoked accounts, and transient probe failures.
      let confirmedReset = null;
      if (currentRoute.reset > now()) {
        confirmedReset = currentRoute.reset;
      } else {
        let report;
        try { report = await usage(currentRoute, state.providers[agent.provider]); }
        catch { throw unavailable(); }
        checkCanceled();
        const status = usageStatus(report, now());
        if (status.kind === "rejected") throw credentialsRejected();
        if (status.kind === "exhausted") confirmedReset = status.reset;
      }

      const home = homeDir();
      const existingHandoff = await recoverHandoff(home, state.owner, agent.id, agent.provider, currentPin);
      checkCanceled();

      if (confirmedReset === null) {
        refreshSubmissionCheck(agent.session, checkCanceled);
        if (existingHandoff) {
          bindHandoff(agent.session, home, existingHandoff, checkCanceled);
          return { action: "continued_after_restart", provider: agent.provider, context: existingHandoff.context };
        }
        return { action: "keep", provider: agent.provider };
      }

      // Confirmed subscription limit on the pinned account.
      if (!manager) {
        throw quotaExhaustedError(confirmedReset);
      }

      const currentLogin = state.mounted.find(account => providerIdFor(account.id) === agent.provider);
      const extraSecrets = mountedSecrets(state.mounted);
      const generation = (existingHandoff?.generation ?? 0) + 1;
      const seed = `${agent.id ?? randomUUID()}:handoff:${generation}`;
      let earliest = confirmedReset;
      let busy = false;

      for (const tier of tiers) {
        const free = tier.filter(({ provider, reset }) => {
          if (provider === agent.provider) return false;
          const login = state.mounted.find(account => providerIdFor(account.id) === provider);
          if (currentLogin?.token && login?.token === currentLogin.token) return false;
          if (reset > now()) {
            earliest = Math.min(earliest, reset);
            return false;
          }
          return true;
        });
        while (free.length) {
          checkCanceled();
          const [route] = free.splice(spread(seed, free.length), 1);
          const { provider, kind } = route;
          const login = state.mounted.find(account => providerIdFor(account.id) === provider);
          const reservation = binding(state.owner, login?.token ?? provider);
          if (pending.has(reservation)) { busy = true; continue; }
          pending.add(reservation);
          try {
            let report;
            try { report = await usage(route, state.providers[provider]); }
            catch { throw unavailable(); }
            checkCanceled();
            const status = usageStatus(report, now());
            if (status.kind === "rejected") continue;
            if (status.kind === "exhausted") {
              earliest = Math.min(earliest, status.reset);
              continue;
            }

            const approvalsSnapshot = snapshotPendingPermissions(agent, { env, extraSecrets });
            const context = await buildContinuationContext({
              agent,
              manager,
              env,
              paseoHome: home,
              extraSecrets,
              readHistory,
              readRelayThread,
              exec,
              pendingApprovalsSnapshot: approvalsSnapshot,
              previousHandoff: existingHandoff,
            });
            checkCanceled();

            const target = modelTarget(state.roster, kind);
            const nextRoute = { provider, kind, model: target?.model, thinkingOptionId: target?.effort };
            const nextPin = binding(state.owner, provider);
            // Never carry another adapter's mode, model, feature values or
            // environment into the replacement harness. Preserve identity and tool policy.
            const nextConfig = {
              ...agent.config,
              provider: nextRoute.provider,
              model: nextRoute.model,
              thinkingOptionId: nextRoute.thinkingOptionId,
              cwd: agent.config?.cwd ?? agent.cwd,
              title: agent.config?.title ?? agent.title,
              providerOptions: undefined,
              featureValues: undefined,
              modeId: undefined,
              env: undefined,
            };
            const nextLabels = { ...agent.labels, [PIN]: nextPin };
            const handoffRecord = {
              version: 1,
              agentId: agent.id,
              owner: state.owner,
              handoffId: randomUUID(),
              generation,
              stage: "preparing",
              fromProvider: agent.provider,
              toProvider: nextRoute.provider,
              toKind: nextRoute.kind,
              toModel: nextRoute.model ?? null,
              toThinkingOptionId: nextRoute.thinkingOptionId ?? null,
              toPin: nextPin,
              createdAt: now(),
              context,
              contextDelivered: false,
              deliveryUncertain: existingHandoff?.deliveryUncertain === true,
              // Both pre-commit renames must leave the source handoff recoverable.
              previous: existingHandoff ?? undefined,
            };
            const restoreOrClearHandoff = async () => {
              if (existingHandoff) {
                await writeHandoff(home, existingHandoff);
              } else {
                await clearHandoff(home, state.owner, agent.id);
              }
            };
            const safeRestoreOrClearHandoff = async () => {
              try {
                await restoreOrClearHandoff();
              } catch {
                process.emitWarning("Could not roll back uncommitted continuation handoff journal.");
              }
            };
            await writeHandoff(home, handoffRecord);
            if (isCanceled()) {
              await safeRestoreOrClearHandoff();
              throw createCanceledError();
            }

            const fromProvider = agent.provider;
            const switched = { ...handoffRecord, stage: "switched" };
            let persistAttempted = false;
            try {
              await replaceSession(manager, agent, nextConfig, nextLabels, {
                checkCanceled,
                onPersistAttempt(replacementSnapshot) {
                  persistAttempted = true;
                  beginReplacementPersistFence(manager, agent.id, replacementSnapshot);
                },
                onPersistCommitted() { releaseReplacementPersistFence(agent.id); },
                onPersistUncertain() { fenceUncertainSnapshotWrites(manager, agent.id); },
                async stage(session) {
                  bindHandoff(session, home, switched, checkCanceled);
                  await writeHandoff(home, switched);
                },
                async validate() {
                  // Context recovery and provider startup can both outlive
                  // the authorization that selected the replacement.
                  const latest = await snapshot();
                  const eligible = tiersFor(latest, now()).flat();
                  const target = eligible.find(item => item.provider === provider && item.kind === kind);
                  const source = eligible.find(item => item.provider === fromProvider && item.kind === currentRoute.kind);
                  const unchanged = (id, before) => {
                    // Profile-only installations have no account mounts.
                    if (!isWorkAccountProviderId(id)) return true;
                    const after = latest.mounted.find(item => providerIdFor(item.id) === id);
                    return sameWorkAccountCredential(before, after);
                  };
                  if (!source || !target || target.reset > now() || latest.owner !== state.owner ||
                      agent.labels?.[PIN] !== currentPin || agent.provider !== fromProvider ||
                      !unchanged(provider, login) || !unchanged(fromProvider, currentLogin)) {
                    throw pinUnavailable();
                  }
                },
              });
            } catch (error) {
              // Once persistSnapshot is invoked, disk commit outcome may be unknown.
              // Preserve both candidates in the journal and fence in-process recovery
              // until the authoritative binding is reloaded from storage.
              if (persistAttempted && agent.provider === fromProvider) {
                fenceUncertainSnapshotWrites(manager, agent.id);
              } else if (!persistAttempted && agent.provider === fromProvider) {
                await safeRestoreOrClearHandoff();
              }
              throw error;
            }

            return {
              action: "continued",
              fromProvider,
              toProvider: nextRoute.provider,
              kind: nextRoute.kind,
              model: nextRoute.model,
              thinkingOptionId: nextRoute.thinkingOptionId,
              context,
            };
          } finally {
            pending.delete(reservation);
          }
        }
      }

      if (busy) throw new Error("Personal Assistant subscriptions are busy. Retry shortly.");
      throw quotaExhaustedError(earliest);
    });
  }

  return {
    async create(input, launch) {
      const requested = input.kind === "session" ? input.config.provider : input.provider?.split("/")[0];
      if (requested !== ASSISTANT_PROVIDER) return launch(input);
      return admitNew(input.agentId ?? randomUUID(), async (route, pin) => {
        // Never carry another adapter's mode, model, feature values or
        // environment into the selected native harness. Preserve tool policy.
        const config = { ...input.config, ...route, providerOptions: undefined, featureValues: undefined, modeId: undefined };
        return launch({ ...input, provider: route.provider, config, mode: undefined, thinking: undefined,
          providerOptions: undefined, env: undefined, labels: { ...input.labels, [PIN]: pin } });
      });
    },
    prepareTurn,
    async checkTurn(agent, ctx) {
      return prepareTurn(ctx?.manager ?? null, agent, ctx);
    },
  };
}

export const assistantRouter = createRouter();
