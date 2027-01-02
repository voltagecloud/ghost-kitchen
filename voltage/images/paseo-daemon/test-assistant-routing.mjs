import assert from "node:assert/strict";
import { drainTurn } from "./test-assistant-stream.mjs";
import { createHash } from "node:crypto";
import { cpSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import {
  HandoffJournalError, MAX_CONTEXT_BYTES, MAX_HANDOFF_BYTES,
  readLocalTimeline, buildContinuationContext, formatContinuationContext, handoffFilePath, readHandoff, writeHandoff,
} from "./assistant-continuation.mjs";
import { PIN, createRouter, limit, readRoster, usageStatus } from "./assistant-routing.mjs";
import { assistantPolicy, workAccountProviders } from "./assistant-providers.mjs";
import { patchAssistantRoutingSources } from "./patch-native-profiles.mjs";
import { buzzProviders } from "./providers.mjs";
import { providerIdFor } from "./usage/server/work-accounts.mjs";
import { createHostedUsageSource } from "./usage/server/usage.mjs";

const owner = "a".repeat(64);
const baseNow = Date.UTC(2026, 0, 1);
const [a, b, c] = ["a", "b", "c"].map(letter => "wa_" + letter.repeat(26));
const wa = providerIdFor;
const input = { kind: "session", agentId: "chat", config: { provider: "buzz-assistant", cwd: "/home/paseo/workspaces/payments" } };
const capture = async request => request;
const launch = router => router.create(input, capture);
const pinned = ({ labels, config }) => ({ id: "chat", provider: config.provider, config, labels });

function makeSession(provider, sessionId = `sess-${provider}-${Math.random().toString(16).slice(2, 8)}`) {
  const prompts = [];
  const subscribers = new Set();
  let closed = false;
  return {
    provider,
    sessionId,
    prompts,
    subscribers,
    get closed() { return closed; },
    subscribe(fn) { subscribers.add(fn); return () => subscribers.delete(fn); },
    describePersistence() { return { provider, sessionId }; },
    async startTurn(prompt) {
      prompts.push(prompt);
      return { turnId: `turn-${prompts.length}` };
    },
    async close() { closed = true; },
  };
}

function makeManager(sessionsByProvider = {}, { onCreate, onPersist } = {}) {
  const created = [];
  const persisted = [];
  const clients = new Map();
  const clientFor = (provider) => {
    if (!clients.has(provider)) {
      clients.set(provider, {
        async createSession(config, launchContext) {
          if (onCreate) await onCreate(provider, config);
          const session = sessionsByProvider[provider]?.() ?? makeSession(provider);
          created.push({ provider, launchContext, config: structuredClone(config), session });
          return session;
        },
      });
    }
    return clients.get(provider);
  };
  return {
    created,
    persisted,
    clients,
    subscribeToSession(agent) {
      if (agent.unsubscribeSession) return;
      const id = agent.id;
      agent.unsubscribeSession = agent.session.subscribe(
        (event, delivery) => this.enqueueSessionEvent?.(id, event, delivery),
        { timelineOwner: true },
      );
    },
    registry: {}, paseoToolPolicies: new Map(),
    requireEnabledProvider() {},
    requireAvailableClient: async ({ provider }) => clientFor(provider),
    launchAgent: async (_id, open) => open(),
    async prepareSessionConfig(config) {
      return { storedConfig: config, launchConfig: config, paseoToolPolicy: config.toolPolicy };
    },
    async buildLaunchContext(agentId) { return { launchContext: { agentId } }; },
    resolveProviderLaunchConfig: config => config,
    launchOptionsFor: () => ({}),
    requireExternalMcpSupport: async () => {},
    normalizeAssistantPersistence: handle => handle,
    async persistSnapshot({ id, provider, config, labels, persistence }) {
      const record = structuredClone({ id, provider, config, labels, persistence });
      persisted.push(record);
      await onPersist?.(record);
    },
    // Keep the stock client seam available to the uncorrected router.
    requireClient: provider => clientFor(provider),
  };
}

function fixture(tiers = [[a], [b], [c]], usage = async () => null, extra = {}) {
  let clock = extra.nowValue ?? baseNow;
  const mounted = extra.mounted ?? [
    { id: a, provider: "codex", alias: "Codex A", token: "at-synthetic-a-token" },
    { id: b, provider: "codex", alias: "Codex B", token: "at-synthetic-b-token" },
    { id: c, provider: "gemini", alias: "Gemini C", login: "synthetic-login-c" },
  ];
  const state = {
    mounted, owner,
    providers: { claude: { enabled: true }, codex: { enabled: true }, ...workAccountProviders(mounted, assistantPolicy({})) },
    roster: {
      enabled: true, pool: { tiers },
      model_policy: {
        default_level: "deep",
        levels: {
          deep: {
            codex: { model: "gpt-5.4", effort: "high" },
            claude: { model: "claude-opus-5-6", effort: "medium" },
            gemini: { model: "gemini-3-pro" },
          },
        },
      },
      accounts: mounted.map(account => ({ ...account, status: "ready", ...(account.token ? { token: true } : {}) })),
    },
  };
  const router = createRouter({
    snapshot: async () => structuredClone(state),
    now: () => clock,
    usage,
    paseoHome: extra.paseoHome ?? null,
    env: extra.env ?? { BUZZ_PASEO_OWNER: owner },
    readHistory: extra.readHistory ?? null,
    readRelayThread: extra.readRelayThread ?? null,
  });
  return { state, router, setNow: value => { clock = value; }, getNow: () => clock };
}

test("session and MCP resolve owner policy before provider defaults, without carrying launch overrides", async () => {
  const { router } = fixture([[b], [a]]);
  const config = { ...input.config, model: "auto", modeId: "override", providerOptions: { unsafe: true }, toolPolicy: { allow: [] } };
  for (const kind of ["session", "mcp"]) {
    const request = await router.create({ ...input, config, kind, provider: "buzz-assistant/auto",
      labels: { parent: "worker" }, env: { OPENAI_API_KEY: "never" }, mode: "override" }, capture);
    assert.equal(request.config.provider, wa(b));
    assert.equal(request.config.model, "gpt-5.4");
    assert.equal(request.config.thinkingOptionId, "high");
    assert.equal(request.config.modeId, undefined);
    assert.equal(request.config.providerOptions, undefined);
    assert.equal(request.env, undefined);
    assert.deepEqual(request.config.toolPolicy, config.toolPolicy);
    assert.equal(request.labels.parent, "worker");
    assert.equal(request.config.cwd, input.config.cwd);
    assert.equal(JSON.stringify(request).includes("never"), false);
  }
});

test("excluded, held, expired, revoked, unavailable, replaced and disabled subscriptions cannot fall through to profile billing", async () => {
  for (const changes of [{ status: "on_hold" }, { status: "revoked" }, { status: "pending" },
    { cleanup_pending: true }, { token_expires_at: baseNow / 1000 }, { needs_signin: true }]) {
    const { router, state } = fixture([[a]]);
    Object.assign(state.roster.accounts[0], changes);
    await assert.rejects(launch(router), /No eligible/);
  }
  const { router, state } = fixture();
  state.providers[wa(a)].enabled = false;
  state.providers[wa(b)].command[2] = a;
  assert.equal((await launch(router)).config.provider, wa(c), "Gemini is a native work account");
  state.mounted.pop();
  await assert.rejects(launch(router), /No eligible/);
  state.roster.marks_unavailable = true;
  await assert.rejects(launch(router), /verify/);
});

test("no configured tiers use ready work accounts, while profile-only enrollment can use Claude and Codex", async () => {
  const { router, state } = fixture([]);
  assert.match((await launch(router)).config.provider, /^wa-/);
  state.mounted = [];
  await assert.rejects(launch(router), /No eligible/);
  state.roster.accounts = [];
  assert.equal((await launch(router)).config.provider, "claude");
  state.providers.claude.enabled = false;
  assert.equal((await launch(router)).config.provider, "codex");
});

test("simultaneous launches reserve distinct same-provider accounts and release on success and failure", async () => {
  const { router } = fixture([[a, b]]);
  const entered = Promise.withResolvers(), release = Promise.withResolvers();
  const first = router.create(input, async request => {
    entered.resolve(request.config.provider);
    await release.promise;
    throw new Error("failed launch");
  });
  const id = await entered.promise;
  const second = await launch(router);
  assert.deepEqual(new Set([id, second.config.provider]), new Set([wa(a), wa(b)]));
  assert.equal((await launch(router)).config.provider, second.config.provider);
  release.resolve();
  await assert.rejects(first, /failed launch/);
  assert.equal((await launch(router)).config.provider, id);
});

test("duplicate token aliases share one reservation and removal outruns a stale mount", async () => {
  const { router, state } = fixture([[a, b]]);
  for (const entry of state.mounted.slice(0, 2)) entry.token = "at-shared";
  for (const entry of state.roster.accounts.slice(0, 2)) delete entry.token;
  await assert.rejects(launch(router), /No eligible/);
  for (const entry of state.roster.accounts.slice(0, 2)) entry.token = true;
  await router.create(input, async () => {
    await assert.rejects(launch(router), /busy/);
  });
  assert.match((await launch(router)).config.provider, /^wa-/);
});

test("a live pin survives tier changes and restart, and never changes provider, pool or owner on healthy resume", async () => {
  const { router, state } = fixture();
  const chat = pinned(await launch(router));
  state.roster.pool.tiers = [[b], [a]];
  const restarted = createRouter({ snapshot: async () => state, usage: async () => null, paseoHome: null });
  await restarted.checkTurn(chat);
  assert.equal((await launch(router)).config.provider, wa(b));
  await assert.rejects(restarted.checkTurn({ ...chat, provider: wa(b) }), /unavailable/);
  state.owner = "d".repeat(64);
  await assert.rejects(restarted.checkTurn(chat), /unavailable/);
  state.owner = owner;
  state.roster.pool.tiers = [[b]];
  await assert.rejects(restarted.checkTurn(chat), /unavailable/);
});

test("limit() and usageStatus() strictly separate rejected authentication from genuine depletion", async () => {
  const resetsAt = ms => new Date(baseNow + ms).toISOString();
  const exhausted = {
    status: "available",
    windows: [
      { remainingPct: 0, resetsAt: resetsAt(10_000) },
      { usedPct: 100, resetsAt: resetsAt(60_000) },
    ],
    balances: [{ unit: "credits", remaining: 100 }],
  };
  const rejected = { status: "unavailable", problem: { kind: "rejected", status: 401, refreshedBy: "claude" } };

  // Table verification across all report shapes.
  assert.equal(limit(exhausted, baseNow), baseNow + 60_000);
  assert.deepEqual(usageStatus(exhausted, baseNow), { kind: "exhausted", reset: baseNow + 60_000 });
  assert.equal(limit(exhausted, baseNow + 60_000), null);
  assert.deepEqual(usageStatus(exhausted, baseNow + 60_000), { kind: "ok" });
  assert.equal(limit({ status: "available", details: [{ id: "codex:limit-reached" }] }, baseNow), Infinity);
  assert.deepEqual(usageStatus({ status: "available", details: [{ id: "codex:limit-reached" }] }, baseNow), { kind: "exhausted", reset: Infinity });
  assert.equal(limit(rejected, baseNow), null, "rejected auth must never be classified as quota limit");
  assert.deepEqual(usageStatus(rejected, baseNow), { kind: "rejected" });
  assert.equal(limit({ status: "unavailable", problem: { kind: "no_quota" } }, baseNow), null);
  assert.deepEqual(usageStatus({ status: "unavailable", problem: { kind: "no_quota" } }, baseNow), { kind: "ok" });
  assert.equal(limit({ status: "error", error: "429 usage endpoint backoff" }, baseNow), null);
  assert.deepEqual(usageStatus({ status: "error", error: "429 usage endpoint backoff" }, baseNow), { kind: "ok" });
  assert.equal(limit(null, baseNow), null);

  let report = { status: "available", windows: [{ remainingPct: 1 }] };
  const { router, state } = fixture([[a], [b]], async route => route.provider === wa(a) ? report : null);
  const chat = pinned(await launch(router));

  // Rejected credentials fail closed and never count as quota exhaustion.
  report = rejected;
  await assert.rejects(router.checkTurn(chat), /credentials were rejected/);
  assert.equal((await launch(router)).config.provider, wa(b), "new launches skip a rejected account");

  // Genuine depletion blocks checkTurn (no manager) with earliest reset, while new launch selects b.
  report = exhausted;
  await assert.rejects(router.checkTurn(chat), /00:01:00\.000Z/);
  assert.equal((await launch(router)).config.provider, wa(b));
  state.roster.accounts[1].exhausted_until = baseNow / 1000 + 30;
  await assert.rejects(launch(router), /00:00:30\.000Z/);
});

test("raw Codex denials override headroom and credits for new launches, checkTurn, and continuation", async () => {
  const bucket = { primary: { usedPercent: 12 }, credits: { hasCredits: true, balance: "250" } };
  let response = { rateLimits: bucket };
  const source = createHostedUsageSource({
    env: {}, readAccounts: async () => [{ id: a, provider: "codex", token: "fixture" }],
    read: async () => response,
  });
  const { router } = fixture([[a], [b]], async ({ provider }, entry) => {
    if (provider !== wa(a)) return null;
    const [command, ...args] = entry.command;
    const [account] = await source.discover({ kind: "session", provider: "codex", launch: { command, args, env: entry.env } });
    return source.fetch(account.input);
  });
  const launched = await launch(router);
  assert.equal(launched.config.provider, wa(a));
  for (response of [
    { ordinaryUsageAllowed: false, rateLimits: bucket },
    { ordinaryUsageAllowed: false },
    { rateLimits: { ...bucket, spendControlReached: true }, rateLimitsByLimitId: { codex: bucket } },
    { rateLimits: bucket, rateLimitsByLimitId: { codex: { spendControlReached: true } } },
  ]) {
    assert.equal((await launch(router)).config.provider, wa(b));
    const readOnlyChat = pinned(structuredClone(launched));
    await assert.rejects(router.checkTurn(readOnlyChat), /quota exhausted/);
    const liveChat = { ...pinned(structuredClone(launched)), session: makeSession(wa(a)) };
    const manager = makeManager();
    const res = await router.prepareTurn(manager, liveChat);
    assert.equal(res.action, "continued");
    assert.equal(liveChat.provider, wa(b));
  }
  response = { ordinaryUsageAllowed: null, rateLimits: { ...bucket, spendControlReached: null } };
  await router.checkTurn(pinned(structuredClone(launched)));
  assert.equal((await launch(router)).config.provider, wa(a));
});

test("same-provider continuation preserves identity, history and tool policy, creates fresh session, and injects context once", async () => {
  let aExhausted = false;
  const resetsAt = new Date(baseNow + 3600_000).toISOString();
  const { router } = fixture(
    [[a], [b]],
    async route => route.provider === wa(a) && aExhausted
      ? { status: "available", windows: [{ remainingPct: 0, resetsAt }] }
      : { status: "available", windows: [{ remainingPct: 80 }] },
    {
      readHistory: async () => ({
        entries: [
          { type: "user_message", text: "Fix flaky payment retry in LAB-418 https://github.com/voltagecloud/ghost-kitchen/pull/197" },
          { type: "assistant_message", text: "Checked retry loop; next step is updating the backoff test." },
        ],
        truncated: false,
        unavailable: false,
      }),
    },
  );
  const launched = await router.create({
    ...input,
    labels: { parent: "inbox-parent" },
    config: { ...input.config, title: "Payment retry fix", toolPolicy: { allow: ["read_only"], deny: ["write"] } },
  }, capture);
  assert.equal(launched.config.provider, wa(a));

  const oldSession = makeSession(wa(a), "old-native-session");
  const receivedEvents = [];
  const agent = {
    id: "chat",
    title: "Payment retry fix",
    cwd: input.config.cwd,
    provider: launched.config.provider,
    config: { ...launched.config, modeId: "plan", providerOptions: { oldOpt: true }, featureValues: { x: 1 }, env: { LEAK: "no" } },
    labels: { ...launched.labels },
    lastModeId: "plan",
    persistence: { provider: wa(a), sessionId: "old-native-session" },
    session: oldSession,
  };
  const manager = makeManager();

  manager.enqueueSessionEvent = (_id, event) => receivedEvents.push(event);
  manager.subscribeToSession(agent);

  // Healthy turn keeps the existing session untouched.
  const keep = await router.prepareTurn(manager, agent);
  assert.equal(keep.action, "keep");
  assert.equal(agent.session, oldSession);
  assert.equal(manager.created.length, 0);

  // Confirmed exhaustion continues on wa(b) in the same visible chat.
  aExhausted = true;
  const switched = await router.prepareTurn(manager, agent);
  assert.equal(switched.action, "continued");
  assert.equal(switched.fromProvider, wa(a));
  assert.equal(switched.toProvider, wa(b));
  assert.equal(agent.id, "chat");
  assert.equal(agent.title, "Payment retry fix");
  assert.equal(agent.provider, wa(b));
  assert.equal(agent.labels.parent, "inbox-parent");
  assert.notEqual(agent.labels[PIN], launched.labels[PIN]);
  assert.deepEqual(agent.config.toolPolicy, { allow: ["read_only"], deny: ["write"] });
  assert.equal(agent.config.cwd, input.config.cwd);
  assert.equal(agent.config.model, "gpt-5.4");
  assert.equal(agent.config.thinkingOptionId, "high");
  assert.equal(agent.config.modeId, undefined);
  assert.equal(agent.config.providerOptions, undefined);
  assert.equal(agent.config.featureValues, undefined);
  assert.equal(agent.config.env, undefined);
  assert.equal(agent.lastModeId, undefined);
  assert.notEqual(agent.session, oldSession);
  assert.equal(oldSession.closed, true, "outgoing native session is closed");
  assert.equal(oldSession.subscribers.size, 0, "outgoing session detached before close");
  assert.equal(agent.session.subscribers.size, 1, "manager attached to replacement session");
  for (const notify of agent.session.subscribers) notify({ type: "turn_completed" });
  assert.deepEqual(receivedEvents, [{ type: "turn_completed" }]);
  assert.equal(agent.persistence.provider, wa(b));
  assert.notEqual(agent.persistence.sessionId, "old-native-session");

  // First turn on fresh session gets bounded structured continuation context ONCE.
  const userPrompt = "Continue with the backoff test";
  await agent.session.startTurn(userPrompt);
  assert.equal(agent.session.prompts.length, 1);
  assert.match(agent.session.prompts[0], /\[Personal Assistant Subscription Continuation\]/);
  assert.match(agent.session.prompts[0], /Goal:/);
  assert.match(agent.session.prompts[0], /Open Work:/);
  assert.match(agent.session.prompts[0], /LAB-418/);
  assert.match(agent.session.prompts[0], /https:\/\/github\.com\/voltagecloud\/ghost-kitchen\/pull\/197/);
  assert.match(agent.session.prompts[0], /Pending Approvals \(Context Only/);
  assert.match(agent.session.prompts[0], /Missing Context:/);
  assert.ok(agent.session.prompts[0].endsWith(userPrompt));

  // Second turn on the same fresh session does NOT re-inject continuation context.
  await router.prepareTurn(manager, agent);
  await agent.session.startTurn("Second follow-up");
  assert.equal(agent.session.prompts[1], "Second follow-up");
});

test("the daemon fixture bounds the first and later reads and rejects duplicate completions", async () => {
  const start = { type: "turn_started", provider: wa(b), turnId: "b1" };
  const done = { ...start, type: "turn_completed" };
  for (const initial of [[], [start]]) {
    const stalled = async function* () {
      yield* initial;
      await new Promise(() => {});
    };
    await assert.rejects(drainTurn("B", stalled, wa(b), 25),
      new RegExp("Timed out draining B .*last event: " + (initial[0]?.type ?? "none")));
  }
  await assert.rejects(drainTurn("B", async function* () {
    yield* [start, done, done];
  }, wa(b)), /exactly one completion/);
  await drainTurn("B", async function* () { yield* [start, done]; }, wa(b));
});

// Provider callbacks are deliberately inaccessible except through subscribe().
function opaqueSession(provider) {
  const session = makeSession(provider);
  delete session.subscribers;
  const listeners = new Set();
  session.subscribe = (listener, options) => {
    assert.equal(options.timelineOwner, true);
    listeners.add(listener);
    return () => listeners.delete(listener);
  };
  session.emit = (event, delivery) => {
    for (const listener of listeners) listener(event, delivery);
  };
  const close = session.close;
  session.close = async () => {
    session.emit({ type: "closed" });
    await close();
  };
  return { session, count: () => listeners.size };
}

test("opaque sessions deliver B's terminal event once and detach A before close", async () => {
  const { state, router } = fixture([[a], [b]]);
  const old = opaqueSession(wa(a)), next = opaqueSession(wa(b));
  const agent = { ...pinned(await launch(router)), session: old.session };
  const manager = makeManager({ [wa(b)]: () => next.session }, {
    onPersist: () => next.session.emit({ type: "premature" }),
  });
  const received = [];
  manager.enqueueSessionEvent = (...args) => received.push(args);
  manager.subscribeToSession(agent);
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
  await router.prepareTurn(manager, agent);
  assert.equal(old.session.closed, true);
  assert.equal(old.count(), 0);
  assert.equal(next.count(), 1);
  old.session.emit({ type: "stale" });
  const { turnId } = await agent.session.startTurn("Inspect status only");
  const terminal = { type: "turn_completed", provider: wa(b), turnId };
  const delivery = { sequence: 42 };
  next.session.emit(terminal, delivery);
  assert.deepEqual(received, [[agent.id, terminal, delivery]]);
  await router.prepareTurn(manager, agent);
  assert.equal(next.count(), 1);
  state.roster.accounts[0].exhausted_until = 0;
  state.roster.accounts[1].status = "revoked";
  await assert.rejects(router.prepareTurn(manager, agent), /unavailable/);
  assert.equal(agent.session, next.session);
  assert.equal(manager.created.length, 1);
  assert.equal(next.session.prompts.length, 1);
  assert.equal(old.session.prompts.length, 0);
  agent.unsubscribeSession();
  assert.equal(next.count(), 0, "manager owns the replacement unsubscribe handle");
});

test("failed subscription or persistence keeps A connected and unwinds B", async t => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-subscription-"));
  t.after(() => rm(home, { recursive: true, force: true }));
  for (const failure of ["subscribe", "attach", "persist"]) {
    const { state, router } = fixture([[a], [b]], async () => null, { paseoHome: home });
    const old = opaqueSession(wa(a)), next = opaqueSession(wa(b));
    const agent = { ...pinned(await launch(router)), session: old.session };
    const manager = makeManager({ [wa(b)]: () => next.session }, {
      onPersist: () => { throw new Error("persist failed"); },
    });
    const received = [];
    manager.enqueueSessionEvent = (_id, event) => received.push(event.type);
    manager.subscribeToSession(agent);
    const original = agent.unsubscribeSession;
    if (failure === "subscribe") {
      next.session.subscribe = () => { throw new Error("subscribe failed"); };
    } else if (failure === "attach") {
      const subscribe = manager.subscribeToSession.bind(manager);
      manager.subscribeToSession = staged => {
        subscribe(staged);
        throw new Error("attach failed");
      };
    }
    state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
    await assert.rejects(router.prepareTurn(manager, agent), new RegExp(failure + " failed"));
    assert.equal(agent.session, old.session);
    assert.equal(agent.unsubscribeSession, original);
    assert.equal(old.count(), 1);
    assert.equal(old.session.closed, false);
    assert.equal(next.count(), 0);
    assert.equal(next.session.closed, true);
    if (failure === "persist") {
      // Unknown persist outcome preserves the journal candidate for restart reconciliation.
      const preserved = await readHandoff(home, owner, agent.id);
      assert.equal(preserved?.stage, "switched");
      assert.equal(preserved?.toProvider, wa(b));
    } else {
      assert.equal(await readHandoff(home, owner, agent.id), null);
    }
    next.session.emit({ type: "stale" });
    old.session.emit({ type: "turn_completed" });
    assert.deepEqual(received, ["turn_completed"]);
  }
});

test("cross-provider continuation (codex -> claude, claude -> gemini, and profile-only claude -> codex)", async () => {
  // 1. Codex work account -> Claude work account -> Gemini work account
  const mounted = [
    { id: a, provider: "codex", alias: "Codex A", token: "at-codex-a" },
    { id: b, provider: "claude", alias: "Claude B", token: "sk-ant-oat01-claude-b" },
    { id: c, provider: "gemini", alias: "Gemini C", login: "synthetic-login-c" },
  ];
  const { state, router } = fixture([[a], [b], [c]], async () => null, { mounted });
  const launched = await launch(router);
  assert.equal(launched.config.provider, wa(a));
  const agent = {
    id: "chat",
    cwd: input.config.cwd,
    provider: wa(a),
    config: { ...launched.config, toolPolicy: { allow: ["buzz_read"] }, modeId: "codex-mode" },
    labels: { ...launched.labels },
    session: makeSession(wa(a)),
  };
  const manager = makeManager();

  // Exhaust Codex A via manager mark -> continues on Claude B with Claude policy model/effort.
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
  const toClaude = await router.prepareTurn(manager, agent);
  assert.equal(toClaude.action, "continued");
  assert.equal(agent.provider, wa(b));
  assert.equal(agent.config.model, "claude-opus-5-6");
  assert.equal(agent.config.thinkingOptionId, "medium");
  assert.equal(agent.config.modeId, undefined);
  assert.deepEqual(agent.config.toolPolicy, { allow: ["buzz_read"] });

  // Exhaust Claude B via manager mark -> continues on Gemini C.
  state.roster.accounts[1].exhausted_until = baseNow / 1000 + 600;
  const toGemini = await router.prepareTurn(manager, agent);
  assert.equal(toGemini.action, "continued");
  assert.equal(agent.provider, wa(c));
  assert.equal(agent.config.model, "gemini-3-pro");
  assert.equal(agent.config.thinkingOptionId, undefined);
  assert.deepEqual(agent.config.toolPolicy, { allow: ["buzz_read"] });

  // Exhaust Gemini C while Claude B resets -> continues back on Claude B.
  state.roster.accounts[2].exhausted_until = baseNow / 1000 + 600;
  state.roster.accounts[1].exhausted_until = 0;
  const backToClaude = await router.prepareTurn(manager, agent);
  assert.equal(backToClaude.action, "continued");
  assert.equal(agent.provider, wa(b));

  // 2. Profile-only installation: Claude -> Codex on confirmed exhaustion.
  let claudeExhausted = false;
  const profile = fixture([], async route => route.provider === "claude" && claudeExhausted
    ? { status: "available", windows: [{ usedPct: 100, resetsAt: new Date(baseNow + 60_000).toISOString() }] }
    : null, { mounted: [] });
  profile.state.roster.accounts = [];
  const pLaunch = await launch(profile.router);
  assert.equal(pLaunch.config.provider, "claude");
  const pAgent = { id: "chat", cwd: input.config.cwd, provider: "claude", config: pLaunch.config, labels: pLaunch.labels, session: makeSession("claude") };
  claudeExhausted = true;
  const pManager = makeManager();
  const pCont = await profile.router.prepareTurn(pManager, pAgent);
  assert.equal(pCont.action, "continued");
  assert.equal(pAgent.provider, "codex");
  assert.equal(pAgent.config.model, "gpt-5.4");
});

test("rejected auth, revoked authorization, arbitrary errors and ambiguous disconnects NEVER trigger continuation", async () => {
  const scenarios = [
    ["rejected credentials (401)", async ({ setUsage }) => setUsage({ status: "unavailable", problem: { kind: "rejected", status: 401 } }), /credentials were rejected/],
    ["usage probe network throw", async ({ setUsageThrow }) => setUsageThrow(new Error("ECONNRESET")), /verify/],
    ["revoked account", async ({ state }) => { state.roster.accounts[0].status = "revoked"; }, /unavailable/],
    ["on_hold account", async ({ state }) => { state.roster.accounts[0].status = "on_hold"; }, /unavailable/],
    ["cleanup_pending account", async ({ state }) => { state.roster.accounts[0].cleanup_pending = true; }, /unavailable/],
    ["needs_signin account", async ({ state }) => { state.roster.accounts[0].needs_signin = true; }, /unavailable/],
    ["expired token", async ({ state }) => { state.roster.accounts[0].token_expires_at = baseNow / 1000; }, /unavailable/],
    ["removed from pool", async ({ state }) => { state.roster.pool.tiers = [[b]]; }, /unavailable/],
    ["disabled provider", async ({ state }) => { state.providers[wa(a)].enabled = false; }, /unavailable/],
    ["owner changed", async ({ state }) => { state.owner = "d".repeat(64); }, /unavailable/],
    ["marks_unavailable", async ({ state }) => { state.roster.marks_unavailable = true; }, /verify/],
  ];

  for (const [label, mutate, expected] of scenarios) {
    let report = null;
    let usageError = null;
    const { state, router } = fixture([[a], [b]], async route => {
      if (route.provider === wa(a)) {
        if (usageError) throw usageError;
        return report;
      }
      return { status: "available", windows: [{ remainingPct: 95 }] };
    });
    const launched = await launch(router);
    const oldSession = makeSession(wa(a));
    const agent = { id: "chat", provider: wa(a), config: launched.config, labels: launched.labels, session: oldSession };
    const manager = makeManager();

    await mutate({ state, setUsage: value => { report = value; }, setUsageThrow: err => { usageError = err; } });
    await assert.rejects(router.prepareTurn(manager, agent), expected, label);
    assert.equal(agent.provider, wa(a), `${label}: must not switch provider`);
    assert.equal(agent.session, oldSession, `${label}: must not replace session`);
    assert.equal(oldSession.closed, false, `${label}: must not close existing session`);
    assert.equal(manager.created.length, 0, `${label}: must not create replacement session`);
  }

  // Non-quota transient usage errors (HTTP 429 on usage endpoint, 5xx, no_quota) and
  // ambiguous prior disconnect text in agent.lastError keep the current session without switching.
  for (const nonQuota of [
    { status: "error", error: "429 · Quota rate limited. Wait for retry." },
    { status: "error", error: "503 Service Unavailable" },
    { status: "unavailable", problem: { kind: "no_quota", detail: "no quota" } },
  ]) {
    const { router } = fixture([[a], [b]], async route => route.provider === wa(a) ? nonQuota : null);
    const launched = await launch(router);
    const oldSession = makeSession(wa(a));
    const agent = {
      id: "chat",
      provider: wa(a),
      config: launched.config,
      labels: launched.labels,
      lastError: "ECONNRESET: stream disconnected; maybe rate limit?",
      session: oldSession,
    };
    const manager = makeManager();
    const res = await router.prepareTurn(manager, agent);
    assert.equal(res.action, "keep");
    assert.equal(agent.provider, wa(a));
    assert.equal(manager.created.length, 0);
  }
});

test("shared-token aliases are excluded as replacement candidates when the underlying login is exhausted", async () => {
  const mounted = [
    { id: a, provider: "codex", alias: "Alias 1", token: "at-same-login-token" },
    { id: b, provider: "codex", alias: "Alias 2", token: "at-same-login-token" },
    { id: c, provider: "gemini", alias: "Distinct Gemini", login: "synthetic-login-c" },
  ];
  const { state, router } = fixture([[a], [b], [c]], async () => null, { mounted });
  const launched = await launch(router);
  assert.equal(launched.config.provider, wa(a));
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
  const agent = { id: "chat", provider: wa(a), config: launched.config, labels: launched.labels, session: makeSession(wa(a)) };
  const manager = makeManager();
  const res = await router.prepareTurn(manager, agent);
  assert.equal(res.action, "continued");
  assert.equal(agent.provider, wa(c), "skips wa(b) because it shares wa(a)'s login token");
});

test("stale approvals are captured as context only (never approved), scrubbed, and cleared on switch", async () => {
  const { state, router } = fixture([[a], [b]], async () => null);
  const launched = await launch(router);
  let canceledCount = 0;
  const pendingMap = new Map([
    ["perm-1", {
      toolName: "buzz_write",
      title: "Post to #releases",
      description: "Send release note",
      cancel() { canceledCount++; },
    }],
    ["perm-2", {
      toolName: "bash",
      title: "Inspect config",
      description: "Check token=ghp_superSecretToken1234567890",
      cancel() { canceledCount++; },
    }],
  ]);
  const oldSession = makeSession(wa(a));
  const agent = {
    id: "chat",
    provider: wa(a),
    config: launched.config,
    labels: launched.labels,
    pendingPermissions: pendingMap,
    attentionReason: "permission",
    requiresAttention: true,
    session: oldSession,
  };
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
  const manager = makeManager();
  const res = await router.prepareTurn(manager, agent);
  assert.equal(res.action, "continued");
  assert.equal(canceledCount, 2, "stale pending approvals canceled");
  assert.equal(agent.pendingPermissions.size, 0, "stale pending permissions cleared");
  assert.equal(agent.attentionReason, null);
  assert.equal(agent.requiresAttention, false);
  assert.equal(oldSession.closed, true);
  assert.equal(res.context.pendingApprovals.length, 2);
  assert.equal(res.context.pendingApprovals[0].approved, false);
  assert.equal(res.context.pendingApprovals[0].contextOnly, true);
  assert.match(res.context.pendingApprovals[0].summary, /buzz_write/);
  assert.equal(JSON.stringify(res.context).includes("ghp_superSecretToken1234567890"), false, "secret scrubbed from approval");
  assert.ok(res.context.missingContext.some(m => /credential/.test(m)), "redaction disclosed in missingContext");

  await agent.session.startTurn("Proceed safely");
  assert.match(agent.session.prompts[0], /Pending Approvals \(Context Only — NOT Approved\):/);
  assert.match(agent.session.prompts[0], /\[NOT APPROVED — previous session\]/);
  assert.equal(agent.session.prompts[0].includes("ghp_superSecretToken1234567890"), false);
});

test("never blindly replays a failed in-flight prompt or duplicates writes on error", async () => {
  const { state, router } = fixture([[a], [b]], async () => null, {
    readHistory: async () => ({
      entries: [
        { type: "user_message", text: "Create PR and post status" },
      ],
      truncated: false,
      unavailable: false,
    }),
  });
  const launched = await launch(router);
  const oldSession = makeSession(wa(a));
  const agent = {
    id: "chat",
    provider: wa(a),
    config: launched.config,
    labels: launched.labels,
    status: "error",
    lastError: "Usage limit reached mid-turn",
    session: oldSession,
  };
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;

  let calls = 0;
  const failingReplacement = makeSession(wa(b));
  const origStart = failingReplacement.startTurn.bind(failingReplacement);
  failingReplacement.startTurn = async (prompt) => {
    calls++;
    await origStart(prompt);
    if (calls === 1) throw new Error("transient downstream error after submit");
    return { turnId: `turn-${calls}` };
  };
  const manager = makeManager({ [wa(b)]: () => failingReplacement });
  const res = await router.prepareTurn(manager, agent);
  assert.equal(res.action, "continued");
  assert.ok(res.context.missingContext.some(m => /previous turn ended before completing/i.test(m)));
  assert.match(res.context.openWork, /check current state before repeating any external write/i);

  // Submitting the user's new prompt sends ONLY once; a failure after submit never auto-replays.
  await assert.rejects(agent.session.startTurn("Check whether the PR exists first"), /transient downstream error/);
  assert.equal(calls, 1, "failed submit must not auto-replay");
  assert.equal(failingReplacement.prompts.length, 1);
  assert.match(failingReplacement.prompts[0], /Check whether the PR exists first/);
  assert.match(failingReplacement.prompts[0], /Do not duplicate writes/);

  // Next user turn does NOT re-inject continuation context.
  await agent.session.startTurn("Now summarize");
  assert.equal(failingReplacement.prompts[1], "Now summarize");
});

test("cancellation during probe, during createSession, and right after commit leaves consistent recoverable state", async () => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-cancel-"));
  try {
    // 1. Canceled during createSession: closes newly created session, releases reservation, leaves agent untouched.
    const { state, router } = fixture([[a], [b]], async () => null, { paseoHome: home });
    const launched = await launch(router);
    const oldSession = makeSession(wa(a));
    const agent = { id: "chat-cancel", provider: wa(a), config: launched.config, labels: launched.labels, session: oldSession };
    state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;

    let canceled = false;
    const enteredCreate = Promise.withResolvers();
    const releaseCreate = Promise.withResolvers();
    const candidateSession = makeSession(wa(b));
    const manager = makeManager({ [wa(b)]: () => candidateSession }, {
      onCreate: async () => {
        enteredCreate.resolve();
        await releaseCreate.promise;
      },
    });
    class CanceledErr extends Error {}
    const pendingTurn = router.prepareTurn(manager, agent, {
      isCanceled: () => canceled,
      createCanceledError: () => new CanceledErr("canceled"),
    });
    await enteredCreate.promise;
    canceled = true;
    releaseCreate.resolve();
    await assert.rejects(pendingTurn, CanceledErr);
    assert.equal(candidateSession.closed, true, "canceled replacement session must be closed");
    assert.equal(agent.provider, wa(a), "agent stays on original provider");
    assert.equal(agent.session, oldSession);
    assert.equal(oldSession.closed, false);
    assert.equal(await readHandoff(home, owner, "chat-cancel"), null, "uncommitted preparing journal cleared");

    // Reservation was released, so a fresh non-canceled turn succeeds immediately.
    const nextManager = makeManager();
    const res = await router.prepareTurn(nextManager, agent, { isCanceled: () => false });
    assert.equal(res.action, "continued");
    assert.equal(agent.provider, wa(b));
    const switchedSession = agent.session;

    // 2. Simulate cancel right after commit (before startTurn runs): next turn in SAME process
    // reuses wrapped session without double-wrapping and still delivers context ONCE.
    assert.ok(await readHandoff(home, owner, "chat-cancel"), "handoff remains pending until first turn starts");
    const afterCancel = await router.prepareTurn(nextManager, agent, { isCanceled: () => false });
    assert.equal(afterCancel.action, "continued_after_restart");
    assert.equal(agent.session, switchedSession);
    await agent.session.startTurn("Actual prompt after cancel");
    assert.equal(switchedSession.prompts.length, 1);
    assert.equal(switchedSession.prompts[0].split("[Personal Assistant Subscription Continuation]").length - 1, 1, "never double-wrapped");
    assert.equal(await readHandoff(home, owner, "chat-cancel"), null, "handoff cleared once delivered");
  } finally {
    await rm(home, { recursive: true, force: true });
  }
});

test("concurrent turns on the same exhausted chat serialize; concurrent different chats reserve distinct accounts", async () => {
  // 1. Two concurrent turns on the SAME exhausted chat create exactly ONE replacement session.
  const { state, router } = fixture([[a], [b], [c]], async () => null);
  const launched = await launch(router);
  const oldSession = makeSession(wa(a));
  const agent = { id: "chat-race", provider: wa(a), config: launched.config, labels: launched.labels, session: oldSession };
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;

  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  const manager = makeManager({}, {
    onCreate: async () => {
      entered.resolve();
      await release.promise;
    },
  });
  const first = router.prepareTurn(manager, agent);
  await entered.promise;
  let canceledWaiter = false;
  const secondCanceled = router.prepareTurn(manager, agent, {
    isCanceled: () => canceledWaiter,
    createCanceledError: () => new Error("waiter-canceled"),
  });
  const third = router.prepareTurn(manager, agent);
  canceledWaiter = true;
  try {
    await assert.rejects(secondCanceled, /waiter-canceled/);
    assert.equal(manager.created.length, 0, "the first turn must still hold the reservation");
  } finally {
    release.resolve();
  }
  const [r1, r3] = await Promise.all([first, third]);
  assert.equal(r1.action, "continued");
  assert.equal(r3.action, "keep");
  assert.equal(manager.created.length, 1, "only one replacement session created for concurrent turns");
  assert.equal(agent.provider, wa(b));

  // 2. Two DIFFERENT exhausted chats hand off concurrently to distinct accounts in the same tier.
  const multi = fixture([[a], [b, c]], async () => null);
  // Start both chats on A before exhausting it. Simultaneous launches would
  // reserve different accounts, so only the handoffs below should overlap.
  async function startOnA(id) {
    const launched = await multi.router.create({ ...input, agentId: id }, capture);
    assert.equal(launched.config.provider, wa(a));
    return { ...pinned(launched), id, session: makeSession(launched.config.provider) };
  }
  const a1 = await startOnA("chat-1");
  const a2 = await startOnA("chat-2");
  multi.state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;

  const hold = Promise.withResolvers();
  const reachedFirst = Promise.withResolvers();
  let firstStarted = false;
  const mMulti = makeManager({}, {
    onCreate: async () => {
      if (!firstStarted) {
        firstStarted = true;
        reachedFirst.resolve();
        await hold.promise;
      }
    },
  });
  const p1 = multi.router.prepareTurn(mMulti, a1);
  await reachedFirst.promise;
  const p2 = await multi.router.prepareTurn(mMulti, a2);
  hold.resolve();
  const res1 = await p1;
  assert.equal(res1.action, "continued");
  assert.equal(p2.action, "continued");
  assert.deepEqual(new Set([a1.provider, a2.provider]), new Set([wa(b), wa(c)]));
});

test("no capacity with a known reset leaves a recoverable chat that resumes after reset or new capacity", async () => {
  const { state, router, setNow } = fixture([[a], [b]], async () => null);
  const launched = await launch(router);
  const oldSession = makeSession(wa(a));
  const agent = {
    id: "chat-recover",
    provider: wa(a),
    config: launched.config,
    labels: { ...launched.labels },
    persistence: { provider: wa(a), sessionId: oldSession.sessionId },
    session: oldSession,
  };
  const manager = makeManager();

  // Both accounts exhausted: wa(a) resets in 60s, wa(b) resets in 30s.
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 60;
  state.roster.accounts[1].exhausted_until = baseNow / 1000 + 30;
  await assert.rejects(router.prepareTurn(manager, agent), /00:00:30\.000Z/);
  assert.equal(agent.provider, wa(a), "no capacity leaves provider unchanged");
  assert.equal(agent.session, oldSession, "no capacity keeps session intact");
  assert.equal(oldSession.closed, false, "no capacity never closes session");
  assert.deepEqual(agent.labels, launched.labels, "pin unchanged");

  // Case A: Clock passes wa(b)'s 30s reset while wa(a) is still exhausted -> same chat continues on wa(b)!
  setNow(baseNow + 31_000);
  const cont = await router.prepareTurn(manager, agent);
  assert.equal(cont.action, "continued");
  assert.equal(agent.provider, wa(b));

  // Case B: Single account exhausted with known reset -> recovers on same account once reset passes!
  const single = fixture([[a]], async () => null);
  const sLaunch = await launch(single.router);
  const sSession = makeSession(wa(a));
  const sAgent = { id: "chat-single", provider: wa(a), config: sLaunch.config, labels: sLaunch.labels, session: sSession };
  single.state.roster.accounts[0].exhausted_until = baseNow / 1000 + 45;
  await assert.rejects(single.router.prepareTurn(makeManager(), sAgent), /00:00:45\.000Z/);
  assert.equal(sSession.closed, false);
  single.setNow(baseNow + 46_000);
  const recovered = await single.router.prepareTurn(makeManager(), sAgent);
  assert.equal(recovered.action, "keep");
  assert.equal(sAgent.provider, wa(a));
  assert.equal(sAgent.session, sSession);
});

test("restart during handoff recovers cleanly across preparing, switched-before-turn, revocation, and post-delivery", async () => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-restart-"));
  try {
    const agentsDir = path.join(home, "agents");
    await mkdir(agentsDir, { recursive: true });
    const { state, router } = fixture([[a], [b], [c]], async () => null, {
      paseoHome: home,
      readHistory: async () => ({
        entries: [{ type: "user_message", text: "Audit deployment pipeline for LAB-418" }],
        truncated: false,
        unavailable: false,
      }),
    });
    const launched = await launch(router);
    const agentFile = path.join(agentsDir, "chat-restart.json");
    await writeFile(agentFile, JSON.stringify({
      id: "chat-restart",
      provider: wa(a),
      config: launched.config,
      labels: launched.labels,
      persistence: { provider: wa(a), sessionId: "orig-session" },
      lastModeId: "old-mode",
    }), { mode: 0o600 });

    // 1. Crash during "preparing": handoff file exists with stage="preparing", disk agent is still wa(a).
    await writeHandoff(home, {
      version: 1, agentId: "chat-restart", owner, handoffId: "stale-prep", generation: 1,
      stage: "preparing", fromProvider: wa(a), toProvider: wa(b), toKind: "codex",
      toPin: "stale", createdAt: baseNow, context: { version: 1, goal: "old", openWork: "old", references: [], pendingApprovals: [], missingContext: [] },
      contextDelivered: false,
    });
    state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
    const restarted1 = createRouter({
      snapshot: async () => structuredClone(state),
      usage: async () => null,
      now: () => baseNow,
      paseoHome: home,
      env: { BUZZ_PASEO_OWNER: owner },
      readHistory: async () => ({
        entries: [{ type: "user_message", text: "Audit deployment pipeline for LAB-418" }],
        truncated: false,
        unavailable: false,
      }),
    });
    const agent1 = { ...JSON.parse(await readFile(agentFile, "utf8")), session: makeSession(wa(a)) };
    const r1 = await restarted1.prepareTurn(makeManager({}, {
      onPersist: data => writeFile(agentFile, JSON.stringify(data)),
    }), agent1);
    assert.equal(r1.action, "continued");
    assert.equal(agent1.provider, wa(b));
    const persistedOnDisk = JSON.parse(await readFile(agentFile, "utf8"));
    assert.equal(persistedOnDisk.provider, wa(b), "agent record on disk updated atomically");
    assert.equal(persistedOnDisk.lastModeId, undefined);
    assert.equal(persistedOnDisk.labels[PIN], agent1.labels[PIN]);

    // 2. Crash right after "switched" BEFORE startTurn ran!
    // Verify handoff file on disk contains no mounted secret tokens.
    const rawHandoff = await readFile(handoffFilePath(home, owner, "chat-restart"), "utf8");
    assert.equal(rawHandoff.includes("at-synthetic-a-token"), false);
    assert.equal(rawHandoff.includes("at-synthetic-b-token"), false);

    // 2a. If replacement wa(b) was revoked while daemon was down, restart MUST fail closed!
    const revokedState = structuredClone(state);
    revokedState.roster.accounts[1].status = "revoked";
    const restartedRevoked = createRouter({
      snapshot: async () => revokedState,
      usage: async () => null,
      now: () => baseNow,
      paseoHome: home,
      env: { BUZZ_PASEO_OWNER: owner },
    });
    const reloadedRevoked = { ...JSON.parse(await readFile(agentFile, "utf8")), session: makeSession(wa(b)) };
    await assert.rejects(restartedRevoked.prepareTurn(makeManager(), reloadedRevoked), /unavailable/);

    // 2b. If replacement wa(b) is still healthy on restart, new router re-wraps fresh session and delivers context ONCE!
    const restarted2 = createRouter({
      snapshot: async () => structuredClone(state),
      usage: async () => null,
      now: () => baseNow,
      paseoHome: home,
      env: { BUZZ_PASEO_OWNER: owner },
    });
    const reloaded = { ...JSON.parse(await readFile(agentFile, "utf8")), session: makeSession(wa(b)) };
    const r2 = await restarted2.prepareTurn(makeManager(), reloaded);
    assert.equal(r2.action, "continued_after_restart");
    await reloaded.session.startTurn("Continue after restart");
    assert.match(reloaded.session.prompts[0], /Audit deployment pipeline for LAB-418/);
    assert.equal(await readHandoff(home, owner, "chat-restart"), null, "delivered handoff cleared");

    // 3. Restart after delivery does NOT re-inject context.
    const restarted3 = createRouter({
      snapshot: async () => structuredClone(state),
      usage: async () => null,
      now: () => baseNow,
      paseoHome: home,
      env: { BUZZ_PASEO_OWNER: owner },
    });
    const reloaded3 = { ...JSON.parse(await readFile(agentFile, "utf8")), session: makeSession(wa(b)) };
    const r3 = await restarted3.prepareTurn(makeManager(), reloaded3);
    assert.equal(r3.action, "keep");
    await reloaded3.session.startTurn("Third turn");
    assert.equal(reloaded3.session.prompts[0], "Third turn");
  } finally {
    await rm(home, { recursive: true, force: true });
  }
});

// Restart with only the persisted agent and journal. Never give the new
// router the original timeline, pending permission handles or input prompt.
async function deliveryFixture(t, replacement) {
  const root = await mkdtemp(path.join(os.tmpdir(), "assistant-delivery-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const home = path.join(root, "live");
  const snapshot = path.join(root, "crash");
  const record = path.join("agents", "chat.json");
  const { state, router } = fixture([[a], [b], [c]], async () => null, {
    paseoHome: home,
    readHistory: async () => ({
      entries: [
        { type: "user_message", text: "Audit the receipt ledger" },
        { type: "assistant_message", text: "Reviewed the ledger schema." },
      ],
      truncated: false, unavailable: false,
    }),
  });
  const original = pinned(await launch(router));
  await mkdir(path.join(home, "agents"), { recursive: true });
  await writeFile(path.join(home, record), JSON.stringify(original));
  const decisions = [];
  const agent = {
    ...original, session: makeSession(wa(a)),
    pendingPermissions: new Map([["old-id", {
      toolName: "buzz_write", title: "Publish receipt",
      cancel() { decisions.push("cancel"); },
      approve() { decisions.push("approve"); },
    }]]),
  };
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
  const manager = makeManager({ [wa(b)]: () => replacement }, {
    onPersist: data => writeFile(path.join(home, record), JSON.stringify(data)),
  });
  assert.equal((await router.prepareTurn(manager, agent)).action, "continued");
  assert.deepEqual(decisions, ["cancel"]);
  assert.equal(agent.pendingPermissions.size, 0);
  const journal = handoffFilePath(home, owner, original.id);
  const switched = await readHandoff(home, owner, original.id);
  assert.equal(switched.stage, "switched");
  assert.equal(switched.context.pendingApprovals.length, 1);
  assert.equal(switched.context.pendingApprovals[0].approved, false);
  assert.equal(switched.context.pendingApprovals[0].contextOnly, true);

  async function restart(from = home, provider = wa(b)) {
    const persisted = JSON.parse(await readFile(path.join(from, record), "utf8"));
    assert.equal(persisted.provider, provider);
    const session = makeSession(provider, persisted.persistence.sessionId);
    const restored = { ...persisted, session };
    const fresh = createRouter({
      paseoHome: from, env: { BUZZ_PASEO_OWNER: owner },
      snapshot: async () => structuredClone(state), usage: async () => null, now: () => baseNow,
    });
    const resumed = makeManager();
    await fresh.prepareTurn(resumed, restored);
    assert.equal(resumed.created.length, 0);
    assert.deepEqual(session.prompts, [], "restart cannot submit work on its own");
    const pending = restored.pendingPermissions;
    assert.equal(pending instanceof Map ? pending.size : Object.keys(pending ?? {}).length, 0);
    await session.startTurn("Inspect status only");
    assert.equal(session.prompts.length, 1);
    const [prompt] = session.prompts;
    assert.match(prompt, /Inspect status only$/);
    assert.doesNotMatch(prompt, /submit-receipt-42|old-id/);
    if (prompt.includes("Publish receipt")) {
      assert.match(prompt, /\[NOT APPROVED — previous session\].*Publish receipt/);
    }
    await session.startTurn("Summarize");
    assert.deepEqual(session.prompts, [prompt, "Summarize"], "context must not repeat");
    assert.deepEqual(decisions, ["cancel"]);
    return prompt;
  }
  return { home, snapshot, journal, restart, router, state, agent, manager };
}

test("a crash just before native submission preserves the handoff across restart", async t => {
  const session = makeSession(wa(b));
  // Intercept the call before the native method executes. Snapshot synchronously
  // so even the wrapper's exception cleanup cannot affect the restart image.
  session.startTurn = new Proxy(session.startTurn, {
    apply() {
      cpSync(home, snapshot, { recursive: true });
      throw new Error("simulated stop before submit");
    },
  });
  const { home, snapshot, restart } = await deliveryFixture(t, session);
  await assert.rejects(session.startTurn("submit-receipt-42"), /simulated stop before submit/);
  assert.deepEqual(session.prompts, []);
  assert.match(await restart(snapshot), /Audit the receipt ledger/);
});

test("a second switch preserves uncertain delivery at both journal renames until the binding commits", async t => {
  const { default: fs } = await import("node:fs/promises");
  const { syncBuiltinESMExports } = await import("node:module");
  const session = makeSession(wa(b));
  session.startTurn = async prompt => {
    session.prompts.push(prompt);
    throw new Error("lost acknowledgment");
  };
  const { home, snapshot, journal, restart, router, state, agent, manager } = await deliveryFixture(t, session);
  await assert.rejects(session.startTurn("submit-receipt-42"), /lost acknowledgment/);
  assert.equal((await readHandoff(home, owner, agent.id)).deliveryUncertain, true);
  state.roster.accounts[1].exhausted_until = baseNow / 1000 + 600;

  // Capture the actual on-disk pair at each rename, before persistSnapshot can commit C.
  const rename = fs.rename;
  const snapshots = [];
  t.mock.method(fs, "rename", async (from, to) => {
    await rename(from, to);
    if (to === journal) {
      const copy = snapshot + snapshots.length;
      cpSync(home, copy, { recursive: true });
      snapshots.push(copy);
    }
  });
  syncBuiltinESMExports();
  try {
    await router.prepareTurn(manager, agent);
  } finally {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  }
  assert.equal(agent.provider, wa(c));
  assert.equal(session.prompts.length, 1);
  assert.deepEqual(agent.session.prompts, []);
  assert.equal(snapshots.length, 2);
  state.roster.accounts[1].exhausted_until = 0;
  const warnings = [];
  for (const copy of [...snapshots, home]) {
    const prompt = await restart(copy, copy === home ? wa(c) : wa(b));
    warnings.push(prompt.match(/Previous submission outcome is uncertain/g)?.length ?? 0);
    assert.equal(await readHandoff(copy, owner, agent.id), null);
  }
  assert.deepEqual(warnings, [1, 1, 1], "warn once on persisted B after either rename and on committed C");
});

test("failed journal removal after acceptance cannot redeliver the handoff", async t => {
  const { default: fs } = await import("node:fs/promises");
  const { syncBuiltinESMExports } = await import("node:module");
  const session = makeSession(wa(b));
  const { journal, restart } = await deliveryFixture(t, session);
  const unlink = fs.unlink;
  let failures = 0;
  t.mock.method(fs, "unlink", async (file, ...args) => {
    if (file !== journal) return unlink(file, ...args);
    failures++;
    throw Object.assign(new Error("journal removal denied"), { code: "EACCES" });
  });
  syncBuiltinESMExports();
  try {
    await session.startTurn("submit-receipt-42");
  } finally {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  }
  assert.equal(failures, 1, "exercise the failed removal");
  assert.equal(session.prompts.length, 1);
  assert.match(session.prompts[0], /Audit the receipt ledger/);
  assert.match(session.prompts[0], /submit-receipt-42$/);
  assert.equal(await restart(), "Inspect status only");
  assert.equal(session.prompts.length, 1);
});

test("a rejected first turn preserves context without resubmitting the prompt", async t => {
  const session = makeSession(wa(b));
  let attempts = 0;
  session.startTurn = async () => {
    attempts++;
    throw new Error("rejected before acceptance");
  };
  const { restart } = await deliveryFixture(t, session);
  await assert.rejects(session.startTurn("submit-receipt-42"), /rejected before acceptance/);
  assert.match(await restart(), /Audit the receipt ledger/);
  assert.equal(attempts, 1);
});

test("an interrupted stream reports uncertain delivery and never repeats a write", async t => {
  const session = makeSession(wa(b));
  const writes = [];
  // The remote side committed a write, but its first acknowledgement was lost.
  session.stream = async function* (prompt) {
    writes.push(prompt);
    throw new Error("stream disconnected");
  };
  const { restart } = await deliveryFixture(t, session);
  const stream = session.stream("submit-receipt-42");
  await assert.rejects(stream.next(), /stream disconnected/);
  assert.equal(writes.length, 1);
  assert.match(writes[0], /submit-receipt-42$/);
  const next = await restart();
  assert.match(next, /(?:delivery|submission|outcome).*(?:uncertain|unknown|unconfirmed)/i);
  assert.equal(writes.length, 1);
});

test("a failed journal update prevents native submission and leaves the original context recoverable", async t => {
  const { default: fs } = await import("node:fs/promises");
  const { syncBuiltinESMExports } = await import("node:module");
  const session = makeSession(wa(b));
  const { journal, restart } = await deliveryFixture(t, session);
  const rename = fs.rename;
  t.mock.method(fs, "rename", async (from, to) => {
    if (to === journal) throw Object.assign(new Error("journal write failed"), { code: "EIO" });
    return rename(from, to);
  });
  syncBuiltinESMExports();
  try {
    await assert.rejects(session.startTurn("submit-receipt-42"), /journal write failed/);
  } finally {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  }
  assert.deepEqual(session.prompts, []);
  const prompt = await restart();
  assert.match(prompt, /Audit the receipt ledger/);
  assert.doesNotMatch(prompt, /outcome is uncertain/);
});

test("only a normally completed stream acknowledges the handoff", async t => {
  for (const cancel of [true, false]) {
    const session = makeSession(wa(b));
    session.stream = async function* (prompt) {
      session.prompts.push(prompt);
      yield "first event";
    };
    const { restart } = await deliveryFixture(t, session);
    const stream = session.stream("submit-receipt-42");
    assert.deepEqual(await stream.next(), { done: false, value: "first event" });
    if (cancel) await stream.return();
    else assert.equal((await stream.next()).done, true);
    assert.equal(session.prompts.length, 1);
    const prompt = await restart();
    if (cancel) assert.match(prompt, /outcome is uncertain/);
    else assert.equal(prompt, "Inspect status only");
  }
});

async function reviewFixture(t) {
  const home = await mkdtemp(path.join(os.tmpdir(), "handoff-"));
  t.after(() => rm(home, { recursive: true, force: true }));
  const { router, state } = fixture([[a], [b]], undefined, { paseoHome: home });
  const agent = { ...pinned(await launch(router)), session: makeSession(wa(a)) };
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
  return { home, agent, router, state, journal: handoffFilePath(home, owner, agent.id) };
}

test("review: a revoked target is discarded before persistence and its grant is rolled back", async t => {
  const { router, agent, state, home } = await reviewFixture(t);
  const old = agent.session;
  const manager = makeManager({}, { onCreate() { state.roster.accounts[1].status = "revoked"; } });
  manager.paseoToolPolicies.set(agent.id, "original");
  await assert.rejects(router.prepareTurn(manager, agent), /unavailable/);
  assert.equal(manager.created[0].session.closed, true);
  assert.deepEqual(manager.created[0].session.prompts, []);
  assert.equal(manager.paseoToolPolicies.get(agent.id), "original");
  assert.equal(agent.session, old);
  assert.equal(old.closed, false);
  assert.equal(manager.persisted.length, 0);
  assert.equal(await readHandoff(home, owner, agent.id), null);
});

test("credential rotation on either mount aborts before retiring the active session", async t => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-rotation-"));
  t.after(() => rm(home, { recursive: true, force: true }));
  const grant = {
    url: "https://synthetic.invalid/oauth/token",
    ca_certificate: "synthetic-certificate",
    refresh_token: "synthetic-refresh",
  };
  const changes = [
    ...Object.keys(grant).map(field => [
      { provider: "codex", grant },
      { provider: "codex", grant: { ...grant, [field]: grant[field] + "-rotated" } },
    ]),
    [{ provider: "gemini", login: "synthetic-login" }, { provider: "gemini", login: "synthetic-replacement" }],
    [{ provider: "codex", grant }, { provider: "codex", token: "at-synthetic-replacement" }],
    [{ provider: "codex", token: "at-synthetic-original" }, { provider: "codex", token: "at-synthetic-replacement" }],
    [{ provider: "codex", grant }, { provider: "gemini", login: "synthetic-replacement" }],
  ];
  for (const index of [0, 1]) {
    for (const [before, after] of changes) {
      const mounted = [a, b].map((id, i) => ({
        id, alias: "Account " + i, ...(i === index ? before : { provider: "codex", token: "at-synthetic-other" }),
      }));
      const { router, state } = fixture([[a], [b]], undefined, { mounted, paseoHome: home });
      const old = makeSession(wa(a));
      const agent = { ...pinned(await launch(router)), session: old };
      const pin = agent.labels[PIN];
      state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
      const manager = makeManager({}, { async onCreate() {
        const journal = await readFile(handoffFilePath(home, owner, agent.id), "utf8");
        assert.doesNotMatch(journal, /synthetic|rotated/);
        const { id, alias } = state.mounted[index];
        state.mounted[index] = { id, alias, ...after };
        state.roster.accounts[index] = { ...state.roster.accounts[index], provider: after.provider, token: !!after.token };
        Object.assign(state.providers, workAccountProviders(state.mounted, assistantPolicy({})));
      } });
      manager.subscribeToSession(agent);
      const unsubscribe = agent.unsubscribeSession;
      manager.paseoToolPolicies.set(agent.id, "original");
      await assert.rejects(router.prepareTurn(manager, agent), /subscription is unavailable/);
      const next = manager.created[0].session;
      assert.equal(next.closed, true);
      assert.equal(next.subscribers.size, 0);
      assert.deepEqual(next.prompts, []);
      assert.equal(manager.persisted.length, 0);
      assert.equal(manager.paseoToolPolicies.get(agent.id), "original");
      assert.equal(agent.provider, wa(a));
      assert.equal(agent.labels[PIN], pin);
      assert.equal(agent.session, old);
      assert.equal(old.closed, false);
      assert.equal(old.subscribers.size, 1);
      assert.equal(agent.unsubscribeSession, unsubscribe);
      assert.equal(await readHandoff(home, owner, agent.id), null);
    }
  }
});

test("unchanged broker and Gemini credentials survive alias updates without entering the journal", async t => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-alias-"));
  t.after(() => rm(home, { recursive: true, force: true }));
  const mounted = [
    { id: a, provider: "codex", alias: "A", grant: {
      url: "https://synthetic.invalid/oauth/token", ca_certificate: "synthetic-ca", refresh_token: "synthetic-seed",
    } },
    { id: b, provider: "gemini", alias: "B", login: "synthetic-login" },
  ];
  const { router, state } = fixture([[a], [b]], undefined, { mounted, paseoHome: home });
  const agent = { ...pinned(await launch(router)), session: makeSession(wa(a)) };
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
  const manager = makeManager({}, { onCreate() {
    for (const account of state.mounted) account.alias += " renamed";
  } });
  assert.equal((await router.prepareTurn(manager, agent)).action, "continued");
  assert.equal(agent.provider, wa(b));
  assert.doesNotMatch(await readFile(handoffFilePath(home, owner, agent.id), "utf8"), /synthetic/);
  assert.doesNotMatch(JSON.stringify(manager.persisted), /synthetic/);
});

test("review: reject malformed persistence before replacing the original session", async t => {
  const { router, agent } = await reviewFixture(t);
  const next = makeSession(wa(b));
  next.describePersistence = () => ({ provider: wa(b), sessionId: null });
  const manager = makeManager({ [wa(b)]: () => next });
  await assert.rejects(router.prepareTurn(manager, agent), /persistence/);
  assert.equal(agent.provider, wa(a));
  assert.equal(next.closed, true);
  assert.equal(manager.persisted.length, 0);
});

for (const method of ["startTurn", "stream"]) {
  test("review: cancellation during journal rename blocks native " + method, async t => {
    const { default: fs } = await import("node:fs/promises");
    const { syncBuiltinESMExports } = await import("node:module");
    const { router, agent, home, journal } = await reviewFixture(t);
    const next = makeSession(wa(b));
    next.stream = async function* (prompt) { this.prompts.push(prompt); yield "done"; };
    const manager = makeManager({ [wa(b)]: () => next });
    const pending = { settled: false };
    agent.timeline = [{ type: "user_message", text: "Recover this context" }];
    await router.prepareTurn(manager, agent, { isCanceled: () => pending.settled });
    const entered = Promise.withResolvers(), release = Promise.withResolvers();
    const rename = fs.rename;
    t.mock.method(fs, "rename", async (from, to) => {
      if (to === journal) { entered.resolve(); await release.promise; }
      return rename(from, to);
    });
    syncBuiltinESMExports();
    try {
      const submitted = method === "stream" ? next.stream("discard").next() : next.startTurn("discard");
      await entered.promise;
      pending.settled = true;
      release.resolve();
      await assert.rejects(submitted, /canceled/);
    } finally {
      release.resolve();
      t.mock.restoreAll();
      syncBuiltinESMExports();
    }
    assert.deepEqual(next.prompts, []);
    assert.equal((await readHandoff(home, owner, agent.id)).deliveryUncertain, false);
    await router.prepareTurn(manager, agent, { isCanceled: () => false });
    await next.startTurn("inspect");
    assert.equal(next.prompts.length, 1);
    assert.match(next.prompts[0], /Recover this context/);
    assert.doesNotMatch(next.prompts[0], /Previous submission outcome is uncertain/);
    assert.doesNotMatch(next.prompts[0], /discard/);
  });
}

test("review: authorization fields cannot reach journal, references or native prompt", async t => {
  const { agent, router, journal } = await reviewFixture(t);
  const secret = "d".repeat(32);
  agent.timeline = [
    { type: "user_message", text: "Authorization: Bearer " + secret + " LAB-999" },
    { type: "assistant_message", text: '{"Proxy-Authorization": "Basic ' + secret + '"}' },
  ];
  await router.prepareTurn(makeManager(), agent);
  const saved = await readFile(journal, "utf8");
  await agent.session.startTurn("check");
  for (const value of [saved, agent.session.prompts[0]]) {
    assert.equal(value.includes(secret), false);
    assert.doesNotMatch(value, /LAB-999/);
    assert.match(value, /omitted/);
  }
});

test("review: production history pages backwards without loading all rows", async () => {
  let pages = 0;
  const manager = {
    getTimeline() { throw new Error("unbounded read"); },
    async fetchTimeline(id, options) {
      assert.equal(id, "chat");
      assert.equal(options.limit, 50);
      assert.equal(options.wholeTurns, false);
      assert.equal(options.direction, pages ? "before" : "tail");
      if (pages) assert.deepEqual(options.cursor, { epoch: "epoch", seq: 1000 - pages * 50, retirementCount: 4 });
      pages++;
      return {
        rows: Array.from({ length: 50 }, () => ({ item: { type: "user_message", text: "page " + pages } })),
        epoch: "epoch", retirementCount: 4, startSeq: 1000 - pages * 50, hasOlder: true,
      };
    },
  };
  const history = await readLocalTimeline(manager, { id: "chat" });
  assert.equal(pages, 6);
  assert.equal(history.entries.length, 300);
  assert.equal(history.entries[0].text, "page 6");
  assert.equal(history.entries.at(-1).text, "page 1");
  assert.equal(history.truncated, true);
});

test("review: missing context and safety instructions survive UTF-8 truncation", () => {
  const text = formatContinuationContext({ goal: "🐈".repeat(5000), missingContext: ["approval history unavailable"] }, true);
  assert.ok(Buffer.byteLength(text) <= MAX_CONTEXT_BYTES);
  assert.match(text, /approval history unavailable/);
  assert.match(text, /Do not duplicate writes/);
  assert.match(text, /NOT granted/);
  assert.match(text, /outcome is uncertain/);
});

test("review: raw relay replies from unshared chats or excluded speakers cannot supply a goal", async t => {
  const { home, agent } = await reviewFixture(t);
  const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
  const root = "b".repeat(64), gateway = "c".repeat(64), other = "e".repeat(64);
  const session = createHash("sha256").update(agent.id).digest("hex");
  await writeFile(path.join(home, "buzz-shared-chats.json"), JSON.stringify({
    chats: { [agent.id]: { channel, root: other, shared: false } },
  }));
  const tags = [["h", channel], ["e", root, "", "reply"], ["t", "paseo:developer"],
    ["paseo", session, "a".repeat(64), "1", "1", "7"]];
  const event = { kind: 9, id: "d".repeat(64), pubkey: gateway, tags, content: "recorded goal" };
  const reads = [];
  const exec = async (_, args) => {
    if (args.includes("users")) return { code: 0, stdout: JSON.stringify([{ pubkey: gateway }]) };
    reads.push(args.at(-1));
    return { code: 0, stdout: JSON.stringify([
      { ...event, pubkey: other, content: "excluded speaker" },
      { ...event, tags: tags.slice(0, 2), content: "arbitrary reply" },
      { ...event, tags: [...tags.slice(0, 3), ["paseo", other, other, "1", "1", "8"]], content: "other chat" },
      event,
    ]) };
  };
  const read = () => buildContinuationContext({ agent, paseoHome: home, exec, env: { BUZZ_PASEO_RECORD_CHANNEL: channel } });
  await read();
  assert.deepEqual(reads, [], "unshared root must not be used");
  await mkdir(path.join(home, "buzz-recording"));
  await writeFile(path.join(home, "buzz-recording", session + ".state.json"), JSON.stringify({ root }));
  const context = await read();
  assert.deepEqual(reads, [root]);
  assert.match(context.goal, /recorded goal/);
  assert.doesNotMatch(JSON.stringify(context), /excluded speaker|arbitrary reply|other chat/);
});

test("bounded structured context enforces UTF-8 byte cap, scrubs secrets and private paths, and falls back to relay records", async () => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-ctx-"));
  try {
    const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
    const rootId = "e".repeat(64);
    const agentId = "chat-relay-fallback";
    const recDir = path.join(home, "buzz-recording");
    await mkdir(recDir, { recursive: true });
    const sessionHash = createHash("sha256").update(agentId).digest("hex");
    await writeFile(path.join(recDir, `${sessionHash}.state.json`), JSON.stringify({ root: rootId, lastSeq: 2, sequence: 2, createdAt: 100 }));

    const env = {
      // The real temp directory can look like an opaque credential on CI.
      PASEO_HOME: "/private/paseo",
      BUZZ_PASEO_RECORD_CHANNEL: channel,
      BUZZ_PRIVATE_KEY: "super-secret-env-key-value",
    };

    // 1. Timeline unavailable -> recovers from read-only relay thread and discloses it in missingContext.
    const ctx = await buildContinuationContext({
      agent: { id: agentId, title: "Release triage", cwd: "/home/paseo/workspaces/billing" },
      env,
      paseoHome: home,
      extraSecrets: ["at-mounted-work-secret-xyz"],
      readHistory: async () => { throw new Error("timeline offline"); },
      readRelayThread: async (coords) => {
        assert.equal(coords.channel, channel);
        assert.equal(coords.root, rootId);
        return {
          entries: [
            { type: "user_message", text: "Investigate LAB-418 invoice bug in " + env.PASEO_HOME + "/config.json" },
            { type: "assistant_message", text: "Saw credential at-mounted-work-secret-xyz and nsec1abc123def" },
            { type: "assistant_message", text: "Opened https://github.com/voltagecloud/ghost-kitchen/issues/42" },
          ],
          truncated: false,
        };
      },
    });
    const formatted = formatContinuationContext(ctx);
    assert.ok(Buffer.byteLength(formatted, "utf8") <= MAX_CONTEXT_BYTES);
    assert.match(formatted, /Goal:\nTitle: Release triage/);
    assert.match(formatted, /LAB-418/);
    assert.ok(ctx.goal.includes("Investigate LAB-418 invoice bug in [private-path]/config.json"));
    assert.ok(ctx.references.includes("LAB-418"));
    assert.equal(formatted.includes(env.PASEO_HOME), false);
    assert.match(formatted, new RegExp(`buzz://message\\?channel=${channel}&id=${rootId}`));
    assert.match(formatted, /workspace:billing/);
    assert.match(formatted, /https:\/\/github\.com\/voltagecloud\/ghost-kitchen\/issues\/42/);
    assert.match(formatted, /recovered bounded messages from the recorded relay thread/);
    assert.match(formatted, /matched credential patterns/);
    assert.equal(formatted.includes("at-mounted-work-secret-xyz"), false);
    assert.equal(formatted.includes("nsec1abc123def"), false);
    assert.equal(formatted.includes("super-secret-env-key-value"), false);
    assert.equal(formatted.includes(home), false, "private daemon home path scrubbed");

    // 2. Huge multibyte history stays strictly within MAX_CONTEXT_BYTES with valid UTF-8 and truncation disclosure.
    const huge = await buildContinuationContext({
      agent: { id: "huge", title: "Multibyte test" },
      env,
      paseoHome: home,
      readHistory: async () => ({
        entries: Array.from({ length: 40 }, (_, i) => ({
          type: i % 2 === 0 ? "user_message" : "assistant_message",
          text: `Turn ${i}: ` + "你好世界".repeat(300),
        })),
        truncated: true,
        unavailable: false,
      }),
    });
    const hugeFormatted = formatContinuationContext(huge);
    assert.ok(Buffer.byteLength(hugeFormatted, "utf8") <= MAX_CONTEXT_BYTES);
    assert.equal(hugeFormatted.includes("\ufffd"), false, "no broken UTF-8 sequences");
    assert.ok(huge.missingContext.some(m => /truncated/i.test(m)));
  } finally {
    await rm(home, { recursive: true, force: true });
  }
});

test("opaque private paths cause the entire field and its references to be omitted", async () => {
  const opaque = "/private/" + "Ab3x".repeat(11);
  const ctx = await buildContinuationContext({
    agent: { id: "opaque-path" },
    env: { PASEO_HOME: opaque },
    paseoHome: null,
    readHistory: async () => ({
      entries: [{ type: "user_message", text: "Inspect LAB-9412 at " + opaque + "/config.json" }],
      truncated: false,
      unavailable: false,
    }),
  });
  assert.equal(ctx.goal, "[field omitted: possible credential]");
  assert.doesNotMatch(JSON.stringify(ctx), /LAB-9412|Inspect|Ab3x|config\.json/);
});

test("patched createAgentCommand and AgentManager seam integrates launch, turn continuation, cancellation and explicit bypass", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "assistant-seam-"));
  try {
    const createStock = `export async function createAgentCommand(dependencies, input) {
    return dependencies.launch(input);
}`;
    const managerStock = `export class AgentTurnStartCanceledError extends Error {}
export class FakeAgentManager {
    trackPendingSubmittedPrompt(options, prompt) { this.tracked.push(prompt); }
    async respondToPermission(agentId, requestId, response) {
        const agent = this.requireAgent(agentId);
        return agent.session.respondToPermission(requestId, response);
    }
    async runTurn(agent, effectivePrompt, pendingRun, options = {}) {
        this.tracked ??= [];
        try {
            this.trackPendingSubmittedPrompt(options, effectivePrompt);
            return await agent.session.startTurn(effectivePrompt);
        } finally {}
    }
}`;
    const patched = patchAssistantRoutingSources(createStock, managerStock);
    assert.throws(() => patchAssistantRoutingSources(patched.create, managerStock), /already applied/);
    assert.throws(() => patchAssistantRoutingSources(createStock, patched.manager), /already applied/);
    assert.throws(() => patchAssistantRoutingSources("changed", managerStock), /Review Paseo/);
    assert.throws(() => patchAssistantRoutingSources(createStock, "changed"), /Review Paseo/);

    // Bind patched sources to a local router module to exercise the exact injected code.
    const routingUrl = pathToFileURL(path.resolve(import.meta.dirname, "assistant-routing.mjs")).href;
    const harnessPath = path.join(dir, "router-harness.mjs");
    await writeFile(harnessPath, `
import { createRouter } from ${JSON.stringify(routingUrl)};
import { assistantPolicy, workAccountProviders } from ${JSON.stringify(pathToFileURL(path.resolve(import.meta.dirname, "assistant-providers.mjs")).href)};
const owner = ${JSON.stringify(owner)};
const [a, b] = [${JSON.stringify(a)}, ${JSON.stringify(b)}];
const mounted = [
  { id: a, provider: "codex", alias: "Codex A", token: "at-seam-a" },
  { id: b, provider: "claude", alias: "Claude B", token: "sk-ant-oat01-seam-b" },
];
export const state = {
  mounted, owner,
  providers: { claude: { enabled: true }, codex: { enabled: true }, ...workAccountProviders(mounted, assistantPolicy({})) },
  roster: {
    enabled: true, pool: { tiers: [[a], [b]] },
    model_policy: { default_level: "deep", levels: { deep: { codex: { model: "gpt-5.4" }, claude: { model: "claude-opus-5-6" } } } },
    accounts: mounted.map(account => ({ ...account, status: "ready", token: true })),
  },
};
export const assistantRouter = createRouter({
  snapshot: async () => structuredClone(state),
  usage: async () => null,
  now: () => ${baseNow},
  paseoHome: ${JSON.stringify(dir)},
  env: { BUZZ_PASEO_OWNER: owner },
});
`);
    const harnessUrl = pathToFileURL(harnessPath).href;
    const createFile = path.join(dir, "create.mjs");
    const managerFile = path.join(dir, "agent-manager.mjs");
    await writeFile(createFile, patched.create.replace("/usr/local/lib/paseo-buzz/assistant-routing.mjs", harnessUrl));
    await writeFile(managerFile, patched.manager.replace("/usr/local/lib/paseo-buzz/assistant-routing.mjs", harnessUrl));

    const { createAgentCommand } = await import(pathToFileURL(createFile).href);
    const { FakeAgentManager, AgentTurnStartCanceledError } = await import(pathToFileURL(managerFile).href);
    const { state } = await import(harnessUrl);

    // 1. Launch via patched createAgentCommand.
    const launched = await createAgentCommand({ launch: async req => req }, {
      kind: "session",
      agentId: "seam-chat",
      config: { provider: "buzz-assistant", cwd: "/home/paseo/workspaces/seam", toolPolicy: { allow: ["read"] } },
    });
    assert.equal(launched.config.provider, wa(a));

    const sA = makeSession(wa(a));
    const sB = makeSession(wa(b));
    const manager = Object.assign(new FakeAgentManager(), makeManager({ [wa(b)]: () => sB }));
    const agent = {
      id: "seam-chat",
      provider: wa(a),
      config: launched.config,
      labels: launched.labels,
      timeline: [{ type: "user_message", text: "Work on seam test" }],
      session: sA,
    };

    // 2. Turn 1 runs on wa(a); Turn 2 after exhaustion continues on wa(b) while keeping visible prompt clean.
    await manager.runTurn(agent, "First prompt", { settled: false });
    assert.deepEqual(sA.prompts, ["First prompt"]);

    state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
    await manager.runTurn(agent, "Second prompt", { settled: false });
    assert.equal(agent.provider, wa(b));
    assert.equal(sA.closed, true);
    assert.equal(manager.tracked.at(-1), "Second prompt", "visible tracked prompt stays clean");
    assert.match(sB.prompts[0], /\[Personal Assistant Subscription Continuation\]/);
    assert.match(sB.prompts[0], /Second prompt$/);

    // 3. Canceled pendingRun fails with AgentTurnStartCanceledError before tracking or submitting.
    await assert.rejects(manager.runTurn(agent, "Canceled prompt", { settled: true }), AgentTurnStartCanceledError);
    assert.equal(sB.prompts.length, 1);

    // 4. Explicit provider chat without buzz.assistant label completely bypasses router.
    const explicitSession = makeSession("claude");
    const explicit = { id: "explicit-chat", provider: "claude", config: { provider: "claude" }, labels: {}, session: explicitSession };
    await manager.runTurn(explicit, "Explicit prompt", { settled: false });
    assert.deepEqual(explicitSession.prompts, ["Explicit prompt"]);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("gateway uses the sandbox manager, never the chat manager or a request-supplied owner", async () => {
  const env = { BUZZ_PASEO_OWNER: owner, BUZZ_PRIVATE_KEY: "synthetic", BUZZ_RELAY_URL: "wss://example.invalid",
    BUZZ_MANAGER_PUBKEY: "b".repeat(64) };
  const manager = "c".repeat(64);
  const execute = async (cmd, args, timeout, signal, stdin, extra) => {
    assert.equal(cmd, "buzz");
    assert.deepEqual(args, ["--format", "json", "paseo", "work-accounts", "roster"]);
    assert.deepEqual(extra, { BUZZ_MANAGER_PUBKEY: manager });
    return { code: 0, stdout: '{"enabled":true}' };
  };
  assert.deepEqual(await readRoster(env, execute, async url => {
    assert.equal(url.protocol, "https:");
    return Response.json({ sandbox_manager: manager });
  }), { enabled: true });
  await assert.rejects(readRoster({ ...env, BUZZ_AUTH_TAG: "foreign" }, execute), /verify/);
});

test("native diagnostics and worker launches bypass the router, manager errors stay private", async () => {
  const router = createRouter({ snapshot: async () => { throw Error("secret"); }, paseoHome: null });
  for (const provider of ["claude", wa(a), "brokkr", "buzz-threads"]) {
    const request = { kind: "session", config: { provider } };
    assert.equal(await router.create(request, capture), request);
    await router.checkTurn({ provider });
    await router.prepareTurn(null, { provider });
  }
  assert.throws(() => buzzProviders([{ id: "buzz-assistant", agent: owner, label: "Other" }], owner, []), /reserved/);
  await assert.rejects(launch(router), error => /verify/.test(error.message) && !error.message.includes("secret"));
});

test("LAB-486: unreadable, malformed, oversized, and non-regular handoff journals fail closed without deleting disk state", async t => {
  const home = await mkdtemp(path.join(os.tmpdir(), "assistant-bad-journal-"));
  t.after(() => rm(home, { recursive: true, force: true }));
  const { router } = fixture([[a], [b]], async () => null, { paseoHome: home });
  const launched = await launch(router);
  const oldSession = makeSession(wa(a));
  const agent = { id: "chat-bad-journal", provider: wa(a), config: launched.config, labels: launched.labels, session: oldSession };
  const journal = handoffFilePath(home, owner, agent.id);
  await mkdir(path.dirname(journal), { recursive: true });

  // 1. Genuinely missing journal (ENOENT) returns null and allows turn preparation.
  assert.equal(await readHandoff(home, owner, agent.id), null);
  assert.equal((await router.prepareTurn(makeManager(), agent)).action, "keep");

  // 2. Malformed JSON, invalid schema, wrong owner/version, invalid previous, and oversized bytes fail closed.
  const cases = [
    ["truncated JSON", '{"version":1,"stage":"switched"'],
    ["literal null JSON", "null"],
    ["non-object JSON", "[]"],
    ["wrong version", JSON.stringify({ version: 2, owner, agentId: agent.id, stage: "switched", handoffId: "h1", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false, context: {} })],
    ["wrong owner", JSON.stringify({ version: 1, owner: "b".repeat(64), agentId: agent.id, stage: "switched", handoffId: "h1", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false, context: {} })],
    ["invalid stage", JSON.stringify({ version: 1, owner, agentId: agent.id, stage: "unknown", handoffId: "h1", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false, context: {} })],
    ["missing context on undelivered switch", JSON.stringify({ version: 1, owner, agentId: agent.id, stage: "switched", handoffId: "h1", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false })],
    ["corrupted switched toPin", JSON.stringify({ version: 1, owner, agentId: agent.id, stage: "switched", handoffId: "h1", toProvider: wa(a), toPin: "corrupted-pin", contextDelivered: false, context: {} })],
    ["corrupted nested previous toPin", JSON.stringify({ version: 1, owner, agentId: agent.id, stage: "switched", handoffId: "h2", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false, context: {}, previous: { version: 1, owner, agentId: agent.id, stage: "switched", handoffId: "h1", toProvider: wa(a), toPin: "corrupted-prev-pin", contextDelivered: false, context: {} } })],
    ["invalid nested previous", JSON.stringify({ version: 1, owner, agentId: agent.id, stage: "switched", handoffId: "h2", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false, context: {}, previous: { version: 1, stage: "bogus" } })],
    ["oversized journal", JSON.stringify({ version: 1, owner, agentId: agent.id, stage: "switched", handoffId: "h3", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false, context: { goal: "x".repeat(MAX_HANDOFF_BYTES) } })],
  ];
  for (const [label, payload] of cases) {
    await writeFile(journal, payload, { mode: 0o600 });
    await assert.rejects(readHandoff(home, owner, agent.id), HandoffJournalError, label);
    await assert.rejects(router.prepareTurn(makeManager(), agent), HandoffJournalError, label);
    assert.equal(await readFile(journal, "utf8"), payload, `${label}: corrupt journal must remain untouched on disk`);
    assert.deepEqual(oldSession.prompts, [], `${label}: must not dispatch a native turn`);
  }

  // 3. Unreadable journal (EACCES on lstat, EIO on readFile) wraps in HandoffJournalError with sanitized message.
  const validPayload = JSON.stringify({ version: 1, owner, agentId: agent.id, stage: "switched", handoffId: "h-fs", toProvider: wa(a), toPin: launched.labels[PIN], contextDelivered: false, context: {} });
  await writeFile(journal, validPayload, { mode: 0o600 });
  const { default: fs } = await import("node:fs/promises");
  const { syncBuiltinESMExports } = await import("node:module");
  for (const [method, code] of [["lstat", "EACCES"], ["readFile", "EIO"]]) {
    const orig = fs[method];
    t.mock.method(fs, method, async (file, ...args) => {
      if (file === journal) throw Object.assign(new Error(`${code}: ${journal}`), { code });
      return orig(file, ...args);
    });
    syncBuiltinESMExports();
    try {
      const checkErr = err => err instanceof HandoffJournalError && err.cause?.code === code && !err.message.includes(home);
      await assert.rejects(readHandoff(home, owner, agent.id), checkErr, `${method} ${code} readHandoff`);
      await assert.rejects(router.prepareTurn(makeManager(), agent), checkErr, `${method} ${code} prepareTurn`);
    } finally {
      t.mock.restoreAll();
      syncBuiltinESMExports();
    }
    assert.equal(await readFile(journal, "utf8"), validPayload, `${method} ${code}: journal preserved on disk`);
    assert.deepEqual(oldSession.prompts, [], `${method} ${code}: no dispatch`);
  }

  // 4. Non-regular file (symlink) fails closed without touching target.
  const target = path.join(home, "target.json");
  await writeFile(target, '{"version":1}', { mode: 0o600 });
  await rm(journal);
  await symlink(target, journal);
  await assert.rejects(readHandoff(home, owner, agent.id), HandoffJournalError, "symlink must fail closed");
  await assert.rejects(router.prepareTurn(makeManager(), agent), HandoffJournalError, "symlink prepareTurn must fail closed");
  assert.equal(await readFile(target, "utf8"), '{"version":1}');
});

test("LAB-486: uncertain persistSnapshot failure (before or after disk commit) preserves both candidates, original error, and warning across restart", async t => {
  for (const commitBeforeThrow of [true, false]) {
    const sessionB = makeSession(wa(b));
    sessionB.startTurn = async prompt => {
      sessionB.prompts.push(prompt);
      throw new Error("lost acknowledgment on B");
    };
    const { home, snapshot, restart, router, state, agent } = await deliveryFixture(t, sessionB);
    await assert.rejects(sessionB.startTurn("submit-receipt-42"), /lost acknowledgment on B/);
    assert.equal((await readHandoff(home, owner, agent.id)).deliveryUncertain, true);

    // Exhaust B so prepareTurn switches B -> C with existing uncertain handoff for B.
    state.roster.accounts[1].exhausted_until = baseNow / 1000 + 600;
    const sessionC = makeSession(wa(c));
    const recordPath = path.join(home, "agents", "chat.json");
    const manager = makeManager({ [wa(c)]: () => sessionC }, {
      async onPersist(data) {
        if (commitBeforeThrow) await writeFile(recordPath, JSON.stringify(data));
        throw new Error("ambiguous storage rename error");
      },
    });

    await assert.rejects(router.prepareTurn(manager, agent), /ambiguous storage rename error/);
    // Original error surfaced; replacement session closed with zero dispatch; in-memory agent stayed on B.
    assert.equal(sessionC.closed, true);
    assert.deepEqual(sessionC.prompts, []);
    assert.equal(agent.provider, wa(b));
    assert.equal(sessionB.prompts.length, 1);

    // Journal MUST preserve BOTH C and previous B (with deliveryUncertain: true).
    const journal = await readHandoff(home, owner, agent.id);
    assert.equal(journal.stage, "switched");
    assert.equal(journal.toProvider, wa(c));
    assert.equal(journal.deliveryUncertain, true);
    assert.equal(journal.previous?.toProvider, wa(b));
    assert.equal(journal.previous?.deliveryUncertain, true);

    // An in-process retry before restart MUST fail closed and NEVER collapse the journal using stale in-memory B.
    state.roster.accounts[1].exhausted_until = 0;
    await assert.rejects(router.prepareTurn(manager, agent), /binding persistence is uncertain/);
    const afterRetry = await readHandoff(home, owner, agent.id);
    assert.equal(afterRetry.toProvider, wa(c));
    assert.equal(afterRetry.previous?.toProvider, wa(b));
    assert.equal(afterRetry.deliveryUncertain, true);
    assert.equal(sessionB.prompts.length, 1);

    // Snapshot crash image and verify restart recovers whichever binding is on disk without losing the warning.
    cpSync(home, snapshot, { recursive: true });
    const expectedProvider = commitBeforeThrow ? wa(c) : wa(b);
    const recoveredPrompt = await restart(snapshot, expectedProvider);
    assert.match(recoveredPrompt, /Previous submission outcome is uncertain/);
    assert.match(recoveredPrompt, /Audit the receipt ledger/);
    assert.equal(await readHandoff(snapshot, owner, agent.id), null);
  }
});

test("LAB-486: pre-commit rollback failure preserves original error (including cancel) and emits warning", async t => {
  const { default: fs } = await import("node:fs/promises");
  const { syncBuiltinESMExports } = await import("node:module");

  for (const mode of ["cancel-after-write", "pre-persist-validate"]) {
    const { router, agent, state, journal } = await reviewFixture(t);
    const warnings = [];
    t.mock.method(process, "emitWarning", warning => warnings.push(String(warning)));
    const unlink = fs.unlink;
    let cancelNow = false;
    class CustomCancelError extends Error {}
    let rollbackFailed = false;
    t.mock.method(fs, "unlink", async (file, ...args) => {
      if (file === journal) {
        rollbackFailed = true;
        throw Object.assign(new Error("unlink rollback EIO"), { code: "EIO" });
      }
      return unlink(file, ...args);
    });
    const rename = fs.rename;
    if (mode === "cancel-after-write") {
      t.mock.method(fs, "rename", async (from, to) => {
        await rename(from, to);
        if (to === journal) cancelNow = true;
      });
    }
    syncBuiltinESMExports();
    try {
      const manager = makeManager({}, {
        onCreate() {
          if (mode === "pre-persist-validate") state.roster.accounts[1].status = "revoked";
        },
      });
      await assert.rejects(
        router.prepareTurn(manager, agent, {
          isCanceled: () => cancelNow,
          createCanceledError: () => new CustomCancelError("original-cancel"),
        }),
        mode === "cancel-after-write" ? CustomCancelError : /subscription is unavailable/,
        `${mode}: rollback failure must never mask the original error`,
      );
    } finally {
      t.mock.restoreAll();
      syncBuiltinESMExports();
    }
    assert.equal(rollbackFailed, true, `${mode}: rollback failure fault was injected`);
    assert.ok(warnings.some(msg => /roll back uncommitted continuation handoff/i.test(msg)), `${mode}: warning emitted`);
    assert.equal(agent.provider, wa(a));
  }
});

test("LAB-486: pre-send cancellation skips journal uncertainty write and preserves pending context without journal", async t => {
  for (const method of ["startTurn", "stream"]) {
    // 1. With durable journal: already-canceled BEFORE send throws before recordDelivery(false),
    //    leaving deliveryUncertain=false so the next non-canceled turn carries no spurious warning.
    const { router, agent, home } = await reviewFixture(t);
    const next = makeSession(wa(b));
    next.stream = async function* (prompt) { this.prompts.push(prompt); yield "ok"; };
    const manager = makeManager({ [wa(b)]: () => next });
    const pending = { canceled: false };
    agent.timeline = [{ type: "user_message", text: "Clean pre-send cancel check" }];
    await router.prepareTurn(manager, agent, { isCanceled: () => pending.canceled });
    assert.equal((await readHandoff(home, owner, agent.id)).deliveryUncertain, false);

    pending.canceled = true;
    const call = method === "stream" ? next.stream("never-sent").next() : next.startTurn("never-sent");
    await assert.rejects(call, /canceled/);
    assert.deepEqual(next.prompts, [], `${method}: canceled turn must never reach native session`);
    assert.equal((await readHandoff(home, owner, agent.id)).deliveryUncertain, false, `${method}: pre-send cancel must not flip deliveryUncertain`);

    pending.canceled = false;
    await router.prepareTurn(manager, agent, { isCanceled: () => false });
    if (method === "stream") {
      const it = next.stream("real-prompt");
      assert.deepEqual(await it.next(), { done: false, value: "ok" });
      assert.equal((await it.next()).done, true);
    } else {
      await next.startTurn("real-prompt");
    }
    assert.equal(next.prompts.length, 1);
    assert.match(next.prompts[0], /Clean pre-send cancel check/);
    assert.doesNotMatch(next.prompts[0], /Previous submission outcome is uncertain/);
    assert.equal(await readHandoff(home, owner, agent.id), null);

    // 2. Without durable journal (paseoHome=null): pre-send cancel restores pending=true so context is not lost.
    const noJournal = fixture([[a], [b]], async () => null, { paseoHome: null });
    const launched = await launch(noJournal.router);
    const nextNoJ = makeSession(wa(b));
    nextNoJ.stream = async function* (prompt) { this.prompts.push(prompt); yield "ok"; };
    const agentNoJ = {
      id: "chat-no-journal-" + method,
      provider: wa(a),
      config: launched.config,
      labels: launched.labels,
      timeline: [{ type: "user_message", text: "Keep context without journal" }],
      session: makeSession(wa(a)),
    };
    noJournal.state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;
    const flag = { canceled: false };
    await noJournal.router.prepareTurn(makeManager({ [wa(b)]: () => nextNoJ }), agentNoJ, { isCanceled: () => flag.canceled });
    // 2a. Already canceled before invocation.
    flag.canceled = true;
    await assert.rejects(method === "stream" ? nextNoJ.stream("skip").next() : nextNoJ.startTurn("skip"), /canceled/);
    assert.deepEqual(nextNoJ.prompts, []);
    // 2b. Canceled immediately after invocation (after begin() resolves, before final pre-dispatch check).
    flag.canceled = false;
    const microtaskCanceled = method === "stream"
      ? nextNoJ.stream("skip-microtask").next()
      : nextNoJ.startTurn("skip-microtask");
    flag.canceled = true;
    await assert.rejects(microtaskCanceled, /canceled/);
    assert.deepEqual(nextNoJ.prompts, []);
    flag.canceled = false;
    await noJournal.router.prepareTurn(makeManager(), agentNoJ, { isCanceled: () => false });
    if (method === "stream") {
      const it = nextNoJ.stream("deliver-now");
      assert.deepEqual(await it.next(), { done: false, value: "ok" });
      assert.equal((await it.next()).done, true);
    } else {
      await nextNoJ.startTurn("deliver-now");
    }
    assert.equal(nextNoJ.prompts.length, 1);
    assert.match(nextNoJ.prompts[0], /Keep context without journal/);
    assert.doesNotMatch(nextNoJ.prompts[0], /Previous submission outcome is uncertain/);
    assert.match(nextNoJ.prompts[0], /deliver-now$/);
  }
});

test("LAB-486: flag-only cancellation wakes queued waiter and cleans up its poll interval", async t => {
  const activeTimers = new Set();
  const realSetInterval = globalThis.setInterval;
  const realClearInterval = globalThis.clearInterval;
  t.mock.method(globalThis, "setInterval", (...args) => {
    const handle = realSetInterval(...args);
    activeTimers.add(handle);
    return handle;
  });
  t.mock.method(globalThis, "clearInterval", handle => {
    activeTimers.delete(handle);
    return realClearInterval(handle);
  });

  const { state, router } = fixture([[a], [b]], async () => null);
  const launched = await launch(router);
  const agent = { id: "chat-flag-timer", provider: wa(a), config: launched.config, labels: launched.labels, session: makeSession(wa(a)) };
  state.roster.accounts[0].exhausted_until = baseNow / 1000 + 600;

  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  const manager = makeManager({}, {
    onCreate: async () => { entered.resolve(); await release.promise; },
  });
  const first = router.prepareTurn(manager, agent);
  await entered.promise;
  let canceled = false;
  const waiter = router.prepareTurn(manager, agent, {
    isCanceled: () => canceled,
    createCanceledError: () => new Error("flag-only-canceled"),
  });
  // Allow the waiter to register its 25ms poll interval, then flip flag only (no AbortSignal).
  await new Promise(resolve => realSetInterval(function once() { realClearInterval(this); resolve(); }, 5));
  assert.equal(activeTimers.size, 1, "flag-only waiter registered poll interval");
  canceled = true;
  await assert.rejects(waiter, /flag-only-canceled/);
  assert.equal(activeTimers.size, 0, "poll interval cleaned up immediately on flag-only cancel");
  release.resolve();
  assert.equal((await first).action, "continued");
  assert.equal(activeTimers.size, 0, "no dangling poll timers remain");
});

test("Personal Assistant skips public-only Grok accounts by default and admits them once raised to private", async () => {
  const g = "wa_" + "g".repeat(26);
  const { state, router } = fixture([[g], [b]], async () => null);
  state.roster.accounts.unshift({
    id: g, provider: "grok", alias: "Personal Grok", org: null, status: "ready", token: false,
  });
  state.mounted.unshift({ id: g, provider: "grok", alias: "Personal Grok", login: Buffer.from(JSON.stringify({ access_token: "grok-tok" })).toString("base64") });
  state.providers[wa(g)] = {
    extends: "acp", enabled: true, command: ["/usr/local/bin/node", "/usr/local/lib/paseo-buzz/work-account-launch.mjs", g, "grok"],
  };

  // Default Grok account (max_data_tier omitted -> public) is skipped in favor of tier-2 Codex account b.
  const first = await launch(router);
  assert.equal(first.config.provider, wa(b));

  // Raising Grok account to private makes tier-1 Grok eligible for the Personal Assistant.
  state.roster.accounts[0].max_data_tier = "private";
  const second = await launch(router);
  assert.equal(second.config.provider, wa(g));

  // Unrecognized/malformed max_data_tier values fail closed (allowlist, not denylist).
  for (const badTier of ["", "unknown", "public", null]) {
    state.roster.accounts[0].max_data_tier = badTier;
    const picked = await launch(router);
    assert.equal(picked.config.provider, wa(b), `tier ${JSON.stringify(badTier)} must be skipped`);
  }

  // An existing chat pinned to Grok fails closed in prepareTurn if max_data_tier is lowered back to public.
  state.roster.accounts[0].max_data_tier = "private";
  const grokLaunch = await launch(router);
  assert.equal(grokLaunch.config.provider, wa(g));
  const grokAgent = { id: "chat-grok", provider: wa(g), config: grokLaunch.config, labels: grokLaunch.labels, session: makeSession(wa(g)) };
  state.roster.accounts[0].max_data_tier = "public";
  const manager = makeManager();
  await assert.rejects(router.prepareTurn(manager, grokAgent), /unavailable/);
  assert.equal(manager.created.length, 0);
});
