// node test-usage-daemon.mjs /path/to/node_modules/@getpaseo/server
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';
import { spawnSync } from 'node:child_process';
import { LAUNCHER, NODE, SHARED_LAUNCHER, providerIdFor } from './usage/server/work-accounts.mjs';
const root = path.resolve(process.argv[2]);
const load = relative => import(pathToFileURL(path.join(root, 'dist/server/server', relative)));
const require = createRequire(path.join(root, 'package.json'));
const { cp, mkdir, mkdtemp, readFile, writeFile, rm } = await import('node:fs/promises');
import assert from 'node:assert/strict';
if (process.env.BUZZ_USAGE_FIXTURE !== 'synthetic') {
  const home = await mkdtemp('/tmp/hosted-usage-home-');
  try {
    for (const scenario of ['profile', 'shared-and-work']) {
      const env = scenario === 'profile'
        ? { PATH: process.env.PATH, HOME: home, PASEO_HOME: path.join(home, '.paseo-profile'), CODEX_ACCESS_TOKEN: 'at-synthetic-fixture-only', CLAUDE_CODE_OAUTH_TOKEN: 'synthetic-claude', BUZZ_USAGE_FIXTURE: 'synthetic', BUZZ_USAGE_SCENARIO: scenario }
        : { PATH: process.env.PATH, HOME: home, PASEO_HOME: path.join(home, '.paseo-shared'), BUZZ_USAGE_FIXTURE: 'synthetic', BUZZ_USAGE_SCENARIO: scenario };
      const child = spawnSync(process.execPath, [fileURLToPath(import.meta.url), root], {
        env, stdio: 'inherit', timeout: 60000,
      });
      assert.equal(child.status, 0, `isolated daemon fixture (${scenario}) passes`);
    }
  } finally { await rm(home, { recursive: true, force: true }); }
  process.exit(0);
}
const { createPaseoDaemon, loadConfig, createRootLogger } = await load('exports.js');
const { DaemonClient } = await import(pathToFileURL(require.resolve('@getpaseo/client/internal/daemon-client')));
assert.equal(JSON.parse(await readFile(path.join(root, 'package.json'))).version, '0.21.6');
const scenario = process.env.BUZZ_USAGE_SCENARIO || 'profile';
const dir = await mkdtemp('/tmp/hosted-usage-daemon-');
let daemon, client;
try {
  await cp(path.join(import.meta.dirname, 'usage'), dir, {recursive:true});
  const entry = dir+'/index.server.ts';
  const fakeClient = (provider, launch) => ({
    provider,
    capabilities: { supportsStreaming: true, supportsSessionPersistence: false, supportsDynamicModes: false, supportsMcpServers: false, supportsReasoningStream: false, supportsToolInvocations: false },
    async isAvailable() { return true; },
    async checkAvailability() { return { available: true }; },
    async listModels() { return []; },
    async listModes() { return []; },
    async getRuntimeInfo() { return { provider, version: 'synthetic', available: true }; },
    async resolveUsageLaunch() { return launch; },
  });
  const paseoHome = process.env.PASEO_HOME || path.join(process.env.HOME, '.paseo');
  await mkdir(paseoHome, { recursive: true });
  if (scenario === 'profile') {
    // Feed the installed adapter and manager a synthetic native completion.
    // No provider, relay, or account files are contacted.
    process.env.BUZZ_PASEO_OWNER = "a".repeat(64);
    process.env.BUZZ_USAGE_EPOCH = "fixture";
    const { CodexAppServerAgentSession } = await load("agent/providers/codex-app-server-agent.js");
    const { AgentManager } = await load("agent/agent-manager.js");
    let completed;
    const adapter = Object.assign(Object.create(CodexAppServerAgentSession.prototype), {
      currentThreadId: "thread", getSubAgentCallIdForThread: () => null, completePendingRootCompactions() {},
      settleStreamRetry() {}, notifySubscribers() {}, clearForegroundTurn() {},
      emitEvent(event) { completed = event; },
    });
    adapter.handleTokenUsageUpdatedNotification({threadId:"thread", tokenUsage:{
      total:{totalTokens:1100}, last:{totalTokens:123,inputTokens:100,cachedInputTokens:90,outputTokens:23},
    }});
    adapter.handleTurnCompletedNotification({threadId:"thread",status:"completed"});
    const manager = { dispatchStreamEventByType() {}, timeline:{stampTurnMetrics() {}}, logger:console };
    const params = {agent:{id:"one",provider:"codex",config:{}}, event:completed, eventTurnId:"one"};
    await AgentManager.prototype.recordStreamEvent.call(manager, params);
    await AgentManager.prototype.recordStreamEvent.call(manager, params);
    await AgentManager.prototype.recordStreamEvent.call(manager, { ...params, options:{fromHistory:true} });
    await writeFile(entry,(await readFile(entry,'utf8')).replace('createRecordedSource()', 'createRecordedSource({readWorkers:async()=>null})'));
    await writeFile(entry,(await readFile(entry,'utf8')).replace('createHostedUsageSource()', 'createHostedUsageSource({read: async () => ({rateLimits:{primary:{usedPercent:42,windowDurationMins:300},credits:{hasCredits:true}}})})'));
    await writeFile(entry,(await readFile(entry,'utf8')).replace('createHostedClaudeUsageSource()', "createHostedClaudeUsageSource({read: async () => ({status:'unavailable',problem:{kind:'rejected',status:403,refreshedBy:'claude'}})})"));
    await writeFile(path.join(paseoHome, 'config.json'), JSON.stringify({
      daemon: { mcp: { enabled: false, injectIntoAgents: false }, browserTools: { enabled: false }, usage: { enabled: true } },
      pluginsEnabled: true,
      plugins: { 'buzz-hosted-usage': { source: 'directory', path: dir, enabled: true } },
      agents: { providers: { claude: { enabled: true }, codex: { enabled: true } } },
      features: { dictation: { enabled: false }, voiceMode: { enabled: false }, webUi: { enabled: false } },
    }));
    const config = {
      ...loadConfig(paseoHome),
      paseoHome,
      listen: '127.0.0.1:0',
      daemonVersion: '0.21.6',
      relay: { enabled: false },
      agentClients: {
        claude: fakeClient('claude', { command: 'claude', args: [], env: { HOME: process.env.HOME, CLAUDE_CODE_OAUTH_TOKEN: process.env.CLAUDE_CODE_OAUTH_TOKEN } }),
        codex: fakeClient('codex', { command: 'codex', args: [], env: { HOME: process.env.HOME, CODEX_ACCESS_TOKEN: process.env.CODEX_ACCESS_TOKEN } }),
      },
    };
    const logger = createRootLogger({ level: 'silent' });
    daemon = await createPaseoDaemon(config, logger, { lazyTerminalWorker: true });
    await daemon.start();
    const target = daemon.getListenTarget();
    client = new DaemonClient({url:`ws://127.0.0.1:${target.port}/ws`,clientId:'test-usage-daemon',appVersion:'0.21.6'});
    await client.connect();
    const reports = await client.listUsageReports();
    assert.equal(reports.reports.find(r => r.sourceId === "buzz-hosted-tokens")?.report?.details?.[0].value, "123");
    const report=reports.reports.find(r=>r.sourceId==='buzz-hosted-codex');
    assert.equal(report?.report?.windows?.[0]?.usedPct,42);
    assert.equal(report.report.details[0].value,'Available');
    assert.equal(reports.reports.find(r=>r.sourceId==='buzz-hosted-claude')?.report?.problem?.status,403);
    await client.patchDaemonConfig({usage:{enabled:false}});
    await assert.rejects(client.listUsageReports(), /Usage is off/);
    await client.patchDaemonConfig({usage:{enabled:true}});
    assert.equal((await client.listUsageReports()).reports.some(r=>r.sourceId==='buzz-hosted-codex'), true);
    console.log('PASS full Paseo0.21.6 daemon/plugin/official-client usage flow with synthetic provider quota');
  } else {
    // Shared ChatGPT login + Claude/Codex work accounts (base Claude disabled).
    const codexWorkId = `wa_${'a'.repeat(26)}`;
    const claudeWorkId = `wa_${'b'.repeat(26)}`;
    const workFile = path.join(dir, 'work-accounts.json');
    await writeFile(workFile, JSON.stringify({
      version: 1,
      accounts: [
        { id: codexWorkId, provider: 'codex', alias: 'Work GPT', token: 'at-work-codex-fixture' },
        { id: claudeWorkId, provider: 'claude', alias: 'Work Claude', token: 'sk-ant-oat01-work-claude-fixture' },
      ],
    }));
    const grantFile = path.join(dir, 'codex-login.json');
    await writeFile(grantFile, JSON.stringify({
      url: 'https://broker.invalid/oauth/token',
      ca_certificate: '-----BEGIN CERTIFICATE-----\nfixture',
      refresh_token: 'acc.' + 'a'.repeat(32) + '.seed',
    }));
    let source = await readFile(entry, 'utf8');
    source = "import { readFile } from 'node:fs/promises';\n" + source;
    source = source.replace(
      'createHostedUsageSource()',
      `createHostedUsageSource({ env: { ...process.env, BUZZ_PASEO_WORK_ACCOUNTS_FILE: ${JSON.stringify(workFile)} }, readSharedGrant: () => readFile(${JSON.stringify(grantFile)}, 'utf8'), read: async () => ({ rateLimits: { primary: { usedPercent: 31, windowDurationMins: 300 } } }), readShared: async () => ({ rateLimits: { primary: { usedPercent: 18, windowDurationMins: 300 } } }) })`
    );
    source = source.replace(
      'createHostedClaudeUsageSource()',
      `createHostedClaudeUsageSource({ env: { ...process.env, BUZZ_PASEO_WORK_ACCOUNTS_FILE: ${JSON.stringify(workFile)} }, read: async () => ({ status: 'available', windows: [{ id: 'five_hour', label: 'Session', summary: true, usedPct: 22, remainingPct: 78, durationSeconds: 18000, resetsAt: null }], balances: [] }) })`
    );
    await writeFile(entry, source);
    await writeFile(path.join(paseoHome, 'config.json'), JSON.stringify({
      daemon: { mcp: { enabled: false, injectIntoAgents: false }, browserTools: { enabled: false }, usage: { enabled: true } },
      pluginsEnabled: true,
      plugins: { 'buzz-hosted-usage': { source: 'directory', path: dir, enabled: true } },
      agents: {
        providers: {
          claude: { enabled: false },
          codex: { enabled: true, command: [NODE, SHARED_LAUNCHER], env: { CODEX_ACCESS_TOKEN: '' } },
          [providerIdFor(codexWorkId)]: { extends: 'codex', label: 'Personal assistant (ChatGPT · Work GPT)', enabled: true, command: [NODE, LAUNCHER, codexWorkId, 'codex'], env: { CODEX_ACCESS_TOKEN: '', CLAUDE_CODE_OAUTH_TOKEN: '' } },
          [providerIdFor(claudeWorkId)]: { extends: 'claude', label: 'Personal assistant (Claude · Work Claude)', enabled: true, command: [NODE, LAUNCHER, claudeWorkId, 'claude'], env: { CODEX_ACCESS_TOKEN: '', CLAUDE_CODE_OAUTH_TOKEN: '' } },
        },
      },
      features: { dictation: { enabled: false }, voiceMode: { enabled: false }, webUi: { enabled: false } },
    }));
    const config = {
      ...loadConfig(paseoHome),
      paseoHome,
      listen: '127.0.0.1:0',
      daemonVersion: '0.21.6',
      relay: { enabled: false },
      agentClients: {
        codex: fakeClient('codex', { command: NODE, args: [SHARED_LAUNCHER], env: { HOME: process.env.HOME, CODEX_ACCESS_TOKEN: '' } }),
        [providerIdFor(codexWorkId)]: fakeClient(providerIdFor(codexWorkId), { command: NODE, args: [LAUNCHER, codexWorkId, 'codex'], env: { HOME: process.env.HOME, CODEX_ACCESS_TOKEN: '' } }),
        [providerIdFor(claudeWorkId)]: fakeClient(providerIdFor(claudeWorkId), { command: NODE, args: [LAUNCHER, claudeWorkId, 'claude'], env: { HOME: process.env.HOME, CLAUDE_CODE_OAUTH_TOKEN: '' } }),
      },
    };
    const logger = createRootLogger({ level: 'silent' });
    daemon = await createPaseoDaemon(config, logger, { lazyTerminalWorker: true });
    await daemon.start();
    const target = daemon.getListenTarget();
    client = new DaemonClient({url:`ws://127.0.0.1:${target.port}/ws`,clientId:'test-usage-daemon-shared',appVersion:'0.21.6'});
    await client.connect();
    const reports = await client.listUsageReports();
    const codexReports = reports.reports.filter(r => r.sourceId === 'buzz-hosted-codex');
    const sharedReport = codexReports.find(r => r.id.startsWith('buzz-hosted-codex:shared-codex-'));
    const workCodexReport = codexReports.find(r => r.id.startsWith(`buzz-hosted-codex:work-${codexWorkId}-`));
    const workClaudeReport = reports.reports.find(r => r.sourceId === 'buzz-hosted-claude' && r.id.startsWith(`buzz-hosted-claude:work-${claudeWorkId}-`));
    assert.equal(sharedReport?.report?.windows?.[0]?.usedPct, 18);
    assert.notEqual(sharedReport?.defaultEnabled, false);
    assert.equal(sharedReport.sourceLabel, "ChatGPT · Profile");
    assert.equal(workCodexReport.sourceLabel, "ChatGPT · Work · Work GPT · aaaaaa");
    assert.equal(workCodexReport?.report?.windows?.[0]?.usedPct, 31);
    assert.equal(workCodexReport?.account?.label, 'ChatGPT · Work · Work GPT · aaaaaa');
    assert.notEqual(workCodexReport?.defaultEnabled, false);
    assert.equal(workClaudeReport?.report?.windows?.[0]?.usedPct, 22);
    assert.equal(workClaudeReport?.account?.label, 'Claude · Work · Work Claude · bbbbbb');
    assert.notEqual(workClaudeReport?.defaultEnabled, false, 'work Claude account stays enabled even when base claude provider is disabled');
    console.log('PASS full Paseo0.21.6 daemon/plugin/official-client shared ChatGPT + global work-accounts usage flow');
  }
} finally {
 await client?.close(); await daemon?.stop(); await rm(dir,{recursive:true,force:true});
}
