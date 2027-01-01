import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { DatabaseSync } from "node:sqlite";
import { createHash } from "node:crypto";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { recordTurn, recorded } from "./usage/server/ledger.mjs";
import { cachedWorkers, createRecordedSource, readLocal } from "./usage/server/summary.mjs";
import { createHostedUsageSource } from "./usage/server/usage.mjs";
import { providerIdFor } from "./usage/server/work-accounts.mjs";

const env = { BUZZ_PASEO_OWNER: "a".repeat(64), BUZZ_USAGE_EPOCH: "one",
  CODEX_ACCESS_TOKEN: "at-profile", PASEO_HOME: await mkdtemp("/tmp/usage-ledger-") };
const accounts = ["a","b","c","d","e"].map((ch, i) => ({
  id: "wa_" + ch.repeat(26), alias: "Team", provider: ["codex","codex","claude","gemini","grok"][i],
  token: "at-synthetic-" + ch,
}));
try {
  const now = Date.now();
  const write = (provider, turn, usage) => recordTurn({ id: "agent", provider }, turn, usage, env, now);
  const codex = (tokens, last) => ({ provider: "codex", session: "thread", tokens, last });
  write("codex", "1", codex(900, 50));
  write("codex", "1", codex(900, 50));
  write("codex", "2", codex(1000, 20));
  write("codex", "3", codex(300, 5));
  write("codex", "4", codex(1000, 20));
  const work = providerIdFor(accounts[0].id);
  write(work, "5", codex(1100, 20));
  write(work, "6", codex(1150, 25));
  write(providerIdFor(accounts[2].id), "7", { provider: "claude", tokens: 700, result: "unique" });
  write("claude", "8", { provider: "claude", tokens: 700, result: "unique" });
  write(providerIdFor(accounts[3].id), "9", { provider: "gemini", tokens: 80 });
  write("buzz-worker", "10", { provider: "gemini", tokens: 120 });
  write(providerIdFor(accounts[4].id), "11", { provider: "grok", tokens: 60 });
  write("grok", "12", { provider: "grok", tokens: 90 });
  write("buzz-worker", "13", { provider: "grok", tokens: 150 });
  assert.deepEqual(recorded(env, now + 86400001), []);
  assert.throws(() => recorded({ ...env, BUZZ_PASEO_OWNER: "b".repeat(64) }, now));
  const readAccounts = async () => accounts;
  const source = createRecordedSource({ env, readAccounts, readWorkers: async () => 120 });
  const snapshot = async () => Object.fromEntries((await source.fetch()).details.map(d => [d.id, d.value]));
  const values = await snapshot();
  assert.equal(values.total, "1,140", "the headline excludes workers, which may overlap hosted turns");
  assert.equal(values.codex, "300");
  assert.equal(values["codex-profile"], "150");
  assert.equal(values["codex-other"], "100");
  assert.equal(values[work], "50");
  assert.equal(values[providerIdFor(accounts[1].id)], "Not recorded");
  assert.equal(values.claude, "700");
  assert.equal(values.gemini, "80");
  assert.equal(values.grok, "60");
  assert.equal(values[providerIdFor(accounts[4].id)], "60");
  assert.equal(values.workers, "120");
  assert.match((await source.fetch()).details.find(d => d.id === "workers").label, /Not in total/);
  accounts[0].alias = "Renamed";
  assert.deepEqual(await snapshot(), values);
  const quota = createHostedUsageSource({env, readAccounts});
  const scope = {kind:"global", launch:{ command:"codex", args:[], env }};
  assert.equal((await quota.discover(scope)).length, 3);
  accounts[0].token = env.CODEX_ACCESS_TOKEN;
  const merged = await quota.discover(scope);
  assert.equal(merged.length, 2);
  assert.match(merged[0].label, /Profile \+ Work · Renamed/);
  assert.equal((await snapshot())["codex-profile"], "200");
  env.BUZZ_USAGE_EPOCH = "two";
  assert.equal((await snapshot())["codex-other"], "250");
  const missing = createRecordedSource({ env, readAccounts, readWorkers: async () => { throw Error("private"); }, readRows: () => [] });
  assert.equal((await missing.fetch()).details[0].value, "Not recorded");
  assert.equal(JSON.stringify(await missing.fetch()).includes("private"), false);
  // Finding 2: a worker transcript of a hosted turn is never added to the headline.
  const overlap = createRecordedSource({ env, readAccounts, readWorkers: async () => 900, readRows: () => [{ provider: "codex", account: "profile-two", tokens: 900 }] });
  const overlapped = Object.fromEntries((await overlap.fetch()).details.map(d => [d.id, d.value]));
  assert.equal(overlapped.total, "900");
  assert.equal(overlapped.workers, "900");
  const workerOnly = createRecordedSource({ env, readAccounts, readWorkers: async () => 900, readRows: () => [] });
  assert.equal((await workerOnly.fetch()).details[0].value, "Not recorded");

  // Finding 3: a part-cap hit is shown as a lower bound; below the cap it is exact.
  const capped = async remote => Object.fromEntries((await createRecordedSource({ env, readAccounts, readWorkers: async () => remote, readRows: () => [] }).fetch()).details.map(d => [d.id, d.value]));
  assert.equal((await capped({ tokens: 120, truncated: false })).workers, "120");
  assert.equal((await capped({ tokens: 120, truncated: true })).workers, "At least 120 · Possibly truncated");
  assert.equal((await capped({ tokens: null, truncated: true })).workers, "Not recorded · Possibly truncated");
  assert.match((await capped({ tokens: 1, truncated: true })).coverage, /128 transcript parts/);

  // Finding 4: a thread this daemon started counts its whole first observation; a resumed one does not.
  {
    const home = await mkdtemp("/tmp/usage-fresh-");
    const e = { ...env, PASEO_HOME: home, BUZZ_USAGE_EPOCH: "fresh" };
    const rec = (turn, usage) => recordTurn({ id: "agent", provider: "codex" }, turn, { provider: "codex", ...usage }, e, now);
    const total = () => recorded(e, now).reduce((sum, row) => sum + row.tokens, 0);
    rec("f1", { session: "fresh-thread", tokens: 900, last: 50, fresh: true });
    assert.equal(total(), 900, "fresh thread: several requests in the first turn all count");
    rec("f1", { session: "fresh-thread", tokens: 900, last: 50, fresh: true });
    assert.equal(total(), 900, "replaying the first observation adds nothing");
    rec("f2", { session: "fresh-thread", tokens: 1000, last: 40, fresh: true });
    assert.equal(total(), 1000, "later turns add only the new tokens");
    rec("r1", { session: "resumed-thread", tokens: 50000, last: 70 });
    assert.equal(total(), 1070, "resumed thread: history before this daemon is not imported");
    rec("r1", { session: "resumed-thread", tokens: 50000, last: 70, fresh: false });
    rec("r2", { session: "resumed-thread", tokens: 50100, last: 100 });
    assert.equal(total(), 1170);
    await rm(home, { recursive: true, force: true });
  }

  // Finding 6: a reused turn id is a distinct turn; the same observation still dedupes.
  {
    const home = await mkdtemp("/tmp/usage-reuse-");
    const e = { ...env, PASEO_HOME: home, BUZZ_USAGE_EPOCH: "reuse" };
    const rec = (turn, usage) => recordTurn({ id: "agent", provider: providerIdFor(accounts[3].id) }, turn, usage, e, now);
    const total = () => recorded(e, now).reduce((sum, row) => sum + row.tokens, 0);
    rec("same", { provider: "gemini", tokens: 10 });
    rec("same", { provider: "gemini", tokens: 10 });
    assert.equal(total(), 10, "a replayed observation dedupes");
    rec("same", { provider: "gemini", tokens: 25 });
    assert.equal(total(), 35, "another turn under the same id counts");
    const codex = (tokens, last) => recordTurn({ id: "agent", provider: "codex" }, "codex-turn-1", { provider: "codex", session: "t", tokens, last, fresh: true }, e, now);
    codex(100, 100); codex(250, 150);
    assert.equal(total(), 35 + 250, "a reused codex turn id with a new total counts");
    await rm(home, { recursive: true, force: true });
  }

  // Finding 5: a busy ledger read is retried a bounded number of times.
  {
    const busyError = Object.assign(new Error("database is locked"), { errcode: 5 });
    let calls = 0; const waits = [];
    const wait = async ms => { waits.push(ms); };
    assert.deepEqual(await readLocal(() => { if (++calls < 3) throw busyError; return [{ provider: "claude", tokens: 1 }]; }, env, { wait }), [{ provider: "claude", tokens: 1 }]);
    assert.equal(calls, 3); assert.deepEqual(waits, [100, 200]);
    calls = 0; await assert.rejects(readLocal(() => { calls++; throw busyError; }, env, { wait, attempts: 4 }), /locked/);
    assert.equal(calls, 4, "a permanently busy ledger stops after the bound");
    calls = 0; await assert.rejects(readLocal(() => { calls++; throw new Error("corrupt"); }, env, { wait }), /corrupt/);
    assert.equal(calls, 1, "other errors are not retried");
    // Real contention: a writer holds the lock past the first attempt, then releases it.
    const home = await mkdtemp("/tmp/usage-busy-");
    const e = { ...env, PASEO_HOME: home, BUZZ_USAGE_EPOCH: "busy" };
    recordTurn({ id: "agent", provider: "claude" }, "b1", { provider: "claude", tokens: 7, result: "busy-1" }, e, now);
    const owner = createHash("sha256").update(JSON.stringify([e.BUZZ_PASEO_OWNER])).digest("hex");
    const writer = new DatabaseSync(join(home, "usage-" + owner + ".sqlite"));
    writer.exec("BEGIN EXCLUSIVE");
    assert.throws(() => recorded(e, now, 0), /locked|busy/i, "the lock really blocks a read");
    setTimeout(() => writer.exec("COMMIT"), 150);
    const rows = await readLocal((x, at) => recorded(x, at, 20), e, { delayMs: 100 });
    assert.equal(rows[0].tokens, 7);
    writer.close();
    await rm(home, { recursive: true, force: true });
  }

  // Finding 5: repeated refreshes share one worker call, per owner, and failures are not cached.
  {
    let clock = 0, calls = 0; const seen = [];
    const read = async e => { calls++; seen.push(e.BUZZ_PASEO_OWNER); return { tokens: calls, truncated: false }; };
    const cached = cachedWorkers(read, { ttlMs: 1000, now: () => clock });
    const a = { BUZZ_PASEO_OWNER: "a".repeat(64) }, b = { BUZZ_PASEO_OWNER: "b".repeat(64) };
    const burst = await Promise.all([cached(a), cached(a), cached(a)]);
    assert.equal(calls, 1, "concurrent refreshes coalesce"); assert.equal(burst[2].tokens, 1);
    assert.equal((await cached(b)).tokens, 2, "another owner never reads this owner's value");
    clock = 999; assert.equal((await cached(a)).tokens, 1, "cached within the window");
    clock = 1000; assert.equal((await cached(a)).tokens, 3, "refetched after the window");
    assert.deepEqual(seen, ["a".repeat(64), "b".repeat(64), "a".repeat(64)]);
    let fail = true, attempts = 0;
    const flaky = cachedWorkers(async () => { attempts++; if (fail) throw Error("down"); return { tokens: 5 }; }, { ttlMs: 1000, now: () => clock });
    await assert.rejects(flaky(a), /down/); fail = false;
    assert.equal((await flaky(a)).tokens, 5, "a failure is not cached"); assert.equal(attempts, 2);
    // Through the source: two fetches inside the window make one CLI call.
    let cli = 0;
    const viaSource = createRecordedSource({ env, readAccounts, readWorkers: async () => { cli++; return { tokens: 1 }; }, readRows: () => [] });
    await viaSource.fetch(); await viaSource.fetch();
    assert.equal(cli, 1);
  }

  // Patched acp-agent.js attributes hostedMeasurement to grok vs gemini via this.defaultCommand.
  {
    const stubRoot = await mkdtemp("/tmp/usage-acp-patch-");
    try {
      for (const dir of ["plugins/usage-sources", "agent/providers/claude"]) {
        await mkdir(join(stubRoot, dir), { recursive: true });
      }
      await writeFile(join(stubRoot, "plugins/index.js"), `
                const ownsProviderLaunch = source.provider !== undefined &&
                    (pluginRegistersProvider || this.builtinPluginIds.has(pluginId));
`);
      await writeFile(join(stubRoot, "agent/providers/codex-app-server-agent.js"), `
this.latestUsage = toAgentUsage(parsed.tokenUsage);
this.currentThreadId = threadId;
        this.instructionSnapshot.recordNewThread(threadId);
usage: this.latestUsage,
            });
        }
        this.clearForegroundTurn();
clearForegroundTurnFields() {}
`);
      await writeFile(join(stubRoot, "agent/providers/claude/agent.js"), `
const x = { provider: "claude", usage, metrics: turnMetrics };
`);
      await writeFile(join(stubRoot, "agent/providers/acp-agent.js"), `
export class ACPAgentSession {
  constructor(options) {
    this.defaultCommand = options.defaultCommand;
    this.currentTurnUsage = { totalTokens: 0 };
    this.events = [];
  }
  finishTurn(ev) { this.events.push(ev); }
  handlePromptResponse(response, turnId) {
    this.finishTurn({
      type: "turn_completed",
      usage: this.currentTurnUsage,
      turnId,
    });
  }
}
`);
      await writeFile(join(stubRoot, "agent/agent-manager.js"), `
export class AgentManager {
  f(params, agent, eventTurnId, options, terminalDisposition) {
    const event = withTurnMetrics(params);
    return event;
  }
}
`);
      await writeFile(join(stubRoot, "plugins/usage-sources/index.js"), `
return this.fetchReportEntries([...sourceKnown.keys()], sourceKnown, options, checkProvider, discoveredReports);
const a = { providerId: entry.sourceId, ...entry,
        sourceLabel: known.source.label, displayName: entry.account.label };
`);
      const patchScript = fileURLToPath(new URL("./patch-hosted-usage-launch.mjs", import.meta.url));
      const ledgerPath = fileURLToPath(new URL("./usage/server/ledger.mjs", import.meta.url));
      execFileSync(process.execPath, [patchScript, join(stubRoot, "plugins/index.js"), ledgerPath]);
      const { ACPAgentSession } = await import(pathToFileURL(join(stubRoot, "agent/providers/acp-agent.js")).href);
      const grokSession = new ACPAgentSession({
        defaultCommand: ["/usr/local/bin/node", "/usr/local/lib/paseo-buzz/work-account-launch.mjs", accounts[4].id, "grok"],
      });
      grokSession.handlePromptResponse({ usage: { totalTokens: 42 } }, "t1");
      assert.deepEqual(grokSession.events[0].hostedMeasurement, { provider: "grok", tokens: 42 });
      const geminiSession = new ACPAgentSession({
        defaultCommand: ["/usr/local/bin/node", "/usr/local/lib/paseo-buzz/work-account-launch.mjs", accounts[3].id, "gemini"],
      });
      geminiSession.handlePromptResponse({ usage: { totalTokens: 17 } }, "t2");
      assert.deepEqual(geminiSession.events[0].hostedMeasurement, { provider: "gemini", tokens: 17 });
      // Negative check: patch-hosted-usage-launch.mjs fails closed on a fresh unpatched tree
      // when this.defaultCommand = options.defaultCommand; is absent from acp-agent.js.
      const badRoot = await mkdtemp("/tmp/usage-acp-patch-neg-");
      try {
        for (const dir of ["plugins/usage-sources", "agent/providers/claude"]) {
          await mkdir(join(badRoot, dir), { recursive: true });
        }
        await writeFile(join(badRoot, "plugins/index.js"), `
                const ownsProviderLaunch = source.provider !== undefined &&
                    (pluginRegistersProvider || this.builtinPluginIds.has(pluginId));
`);
        await writeFile(join(badRoot, "agent/providers/codex-app-server-agent.js"), `
this.latestUsage = toAgentUsage(parsed.tokenUsage);
this.currentThreadId = threadId;
        this.instructionSnapshot.recordNewThread(threadId);
usage: this.latestUsage,
            });
        }
        this.clearForegroundTurn();
clearForegroundTurnFields() {}
`);
        await writeFile(join(badRoot, "agent/providers/claude/agent.js"), `
const x = { provider: "claude", usage, metrics: turnMetrics };
`);
        await writeFile(join(badRoot, "agent/providers/acp-agent.js"), `
export class ACPAgentSession {
  constructor(options) { this.events = []; }
  handlePromptResponse(response, turnId) {
    this.emit({ type: "turn_completed", usage: this.currentTurnUsage, });
  }
}
`);
        await writeFile(join(badRoot, "agent/agent-manager.js"), `
export class AgentManager {
  f(params, agent, eventTurnId, options, terminalDisposition) {
    const event = withTurnMetrics(params);
    return event;
  }
}
`);
        await writeFile(join(badRoot, "plugins/usage-sources/index.js"), `
return this.fetchReportEntries([...sourceKnown.keys()], sourceKnown, options, checkProvider, discoveredReports);
const a = { providerId: entry.sourceId, ...entry,
        sourceLabel: known.source.label, displayName: entry.account.label };
`);
        let failed = false;
        try {
          execFileSync(process.execPath, [patchScript, join(badRoot, "plugins/index.js"), ledgerPath], {
            stdio: "pipe",
            encoding: "utf8",
          });
        } catch (err) {
          failed = true;
          assert.match(String(err.stderr || err.message), /Review hosted ACP command attribution in agent\/providers\/acp-agent\.js/);
        }
        assert.equal(failed, true, "expected patch-hosted-usage-launch.mjs to fail closed without this.defaultCommand");
      } finally {
        await rm(badRoot, { recursive: true, force: true });
      }
    } finally {
      await rm(stubRoot, { recursive: true, force: true });
    }
  }
  console.log("PASS recorded usage reconciliation, refresh, counter replay, switching, aliases and isolation");
} finally { await rm(env.PASEO_HOME, {recursive:true, force:true}); }
