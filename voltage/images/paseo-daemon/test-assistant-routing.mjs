import assert from "node:assert/strict";
import { test } from "node:test";
import { createRouter, limit, readRoster } from "./assistant-routing.mjs";
import { assistantPolicy, workAccountProviders } from "./assistant-providers.mjs";
import { buzzProviders } from "./providers.mjs";
import { providerIdFor } from "./usage/server/work-accounts.mjs";
import { createHostedUsageSource } from "./usage/server/usage.mjs";

const owner = "a".repeat(64), now = Date.UTC(2026, 0, 1);
const [a, b, c] = ["a", "b", "c"].map(letter => "wa_" + letter.repeat(26));
const wa = providerIdFor;
const input = { kind: "session", agentId: "chat", config: { provider: "buzz-assistant", cwd: "/chat" } };
const capture = async request => request;
const launch = router => router.create(input, capture);
const pinned = ({ labels, config }) => ({ id: "chat", provider: config.provider, labels });

function fixture(tiers = [[a], [b], [c]], usage = async () => null) {
  const mounted = [a, b, c].map((id, i) => ({ id, provider: i === 2 ? "gemini" : "codex", alias: "Same name" }));
  const state = {
    mounted, owner,
    providers: { claude: { enabled: true }, codex: { enabled: true }, ...workAccountProviders(mounted, assistantPolicy({})) },
    roster: {
      enabled: true, pool: { tiers },
      model_policy: { default_level: "deep", levels: { deep: { codex: { model: "gpt-5.4", effort: "high" } } } },
      accounts: mounted.map(account => ({ ...account, status: "ready" })),
    },
  };
  const router = createRouter({ snapshot: async () => structuredClone(state), now: () => now, usage });
  return { state, router };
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
    assert.equal(request.config.cwd, "/chat");
    assert.equal(JSON.stringify(request).includes("never"), false);
  }
});

test("excluded, held, expired, revoked, unavailable, replaced and disabled subscriptions cannot fall through to profile billing", async () => {
  for (const changes of [{ status: "on_hold" }, { status: "revoked" }, { status: "pending" },
    { cleanup_pending: true }, { token_expires_at: now / 1000 }, { needs_signin: true }]) {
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
  await assert.rejects(launch(router), /No eligible/);
  for (const entry of state.roster.accounts.slice(0, 2)) entry.token = true;
  await router.create(input, async () => {
    await assert.rejects(launch(router), /busy/);
  });
  assert.match((await launch(router)).config.provider, /^wa-/);
});

test("a live pin survives tier changes and restart, and never changes provider, pool or owner on resume", async () => {
  const { router, state } = fixture();
  const chat = pinned(await launch(router));
  state.roster.pool.tiers = [[b], [a]];
  const restarted = createRouter({ snapshot: async () => state, usage: async () => null });
  await restarted.checkTurn(chat);
  assert.equal((await launch(router)).config.provider, wa(b));
  await assert.rejects(restarted.checkTurn({ ...chat, provider: wa(b) }), /unavailable/);
  state.owner = "d".repeat(64);
  await assert.rejects(restarted.checkTurn(chat), /unavailable/);
  state.owner = owner;
  state.roster.pool.tiers = [[b]];
  await assert.rejects(restarted.checkTurn(chat), /unavailable/);
});

test("fresh exhaustion blocks the pin despite paid credits and reports the first usable reset across accounts", async () => {
  const resetsAt = ms => new Date(now + ms).toISOString();
  const exhausted = { status: "available", windows: [
    { remainingPct: 0, resetsAt: resetsAt(10_000) }, { usedPct: 100, resetsAt: resetsAt(60_000) },
  ], balances: [{ unit: "credits", remaining: 100 }] };
  let report = { status: "available", windows: [{ remainingPct: 1 }] };
  const { router, state } = fixture([[a], [b]], async route => route.provider === wa(a) ? report : null);
  const chat = pinned(await launch(router));
  report = exhausted;
  await assert.rejects(router.checkTurn(chat), /00:01:00.000Z/);
  assert.equal((await launch(router)).config.provider, wa(b));
  state.roster.accounts[1].exhausted_until = now / 1000 + 30;
  await assert.rejects(launch(router), /00:00:30.000Z/);
  assert.equal(limit(exhausted, now + 60_000), null);
  assert.equal(limit({ status: "available", details: [{ id: "codex:limit-reached" }] }, now), Infinity);
  assert.equal(limit({ status: "unavailable", problem: { kind: "rejected" } }, now), Infinity);
  assert.equal(limit({ status: "unavailable" }, now), null);
});

test("raw Codex denials override headroom and credits for new launches and pinned turns", async () => {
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
  const chat = pinned(await launch(router));
  assert.equal(chat.provider, wa(a));
  for (response of [
    { ordinaryUsageAllowed: false, rateLimits: bucket },
    { ordinaryUsageAllowed: false },
    { rateLimits: { ...bucket, spendControlReached: true }, rateLimitsByLimitId: { codex: bucket } },
    { rateLimits: bucket, rateLimitsByLimitId: { codex: { spendControlReached: true } } },
  ]) {
    assert.equal((await launch(router)).config.provider, wa(b));
    await assert.rejects(router.checkTurn(chat), /unavailable/);
  }
  response = { ordinaryUsageAllowed: null, rateLimits: { ...bucket, spendControlReached: null } };
  await router.checkTurn(chat);
  assert.equal((await launch(router)).config.provider, wa(a));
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
  const router = createRouter({ snapshot: async () => { throw Error("secret"); } });
  for (const provider of ["claude", wa(a), "brokkr", "buzz-threads"]) {
    const request = { kind: "session", config: { provider } };
    assert.equal(await router.create(request, capture), request);
    await router.checkTurn({ provider });
  }
  assert.throws(() => buzzProviders([{ id: "buzz-assistant", agent: owner, label: "Other" }], owner, []), /reserved/);
  await assert.rejects(launch(router), error => /verify/.test(error.message) && !error.message.includes("secret"));
});
