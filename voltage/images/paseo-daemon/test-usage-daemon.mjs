// node test-usage-daemon.mjs /path/to/node_modules/@getpaseo/server
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';
import { spawnSync } from 'node:child_process';
const root = path.resolve(process.argv[2]);
const load = relative => import(pathToFileURL(path.join(root, 'dist/server/server', relative)));
const require = createRequire(path.join(root, 'package.json'));
const { cp, mkdir, mkdtemp, readFile, writeFile, rm } = await import('node:fs/promises');
import assert from 'node:assert/strict';
if (process.env.BUZZ_USAGE_FIXTURE !== 'synthetic') {
  const home = await mkdtemp('/tmp/hosted-usage-home-');
  try {
    const child = spawnSync(process.execPath, [fileURLToPath(import.meta.url), root], {
      env: { PATH: process.env.PATH, HOME: home, PASEO_HOME: path.join(home, '.paseo'), CODEX_ACCESS_TOKEN: 'at-synthetic-fixture-only', CLAUDE_CODE_OAUTH_TOKEN:'synthetic-claude', BUZZ_USAGE_FIXTURE: 'synthetic' },
      stdio: 'inherit', timeout: 60000,
    });
    assert.equal(child.status, 0, 'isolated daemon fixture passes');
  } finally { await rm(home, { recursive: true, force: true }); }
  process.exit(0);
}
const { createPaseoDaemon, loadConfig, createRootLogger } = await load('exports.js');
const { DaemonClient } = await import(pathToFileURL(require.resolve('@getpaseo/client/internal/daemon-client')));
assert.equal(JSON.parse(await readFile(path.join(root, 'package.json'))).version, '0.21.6');
const dir = await mkdtemp('/tmp/hosted-usage-daemon-');
let daemon, client;
try {
  await cp(path.join(import.meta.dirname, 'usage'), dir, {recursive:true});
  const entry = dir+'/index.server.ts';
  await writeFile(entry,(await readFile(entry,'utf8')).replace('createHostedUsageSource()', 'createHostedUsageSource({read: async () => ({rateLimits:{primary:{usedPercent:42,windowDurationMins:300},credits:{hasCredits:true}}})})'));
  await writeFile(entry,(await readFile(entry,'utf8')).replace('createHostedClaudeUsageSource()', "createHostedClaudeUsageSource({read: async () => ({status:'unavailable',problem:{kind:'rejected',status:403,refreshedBy:'claude'}})})"));
  const fakeClient = (provider, tokenEnv) => ({
    provider,
    capabilities: { supportsStreaming: true, supportsSessionPersistence: false, supportsDynamicModes: false, supportsMcpServers: false, supportsReasoningStream: false, supportsToolInvocations: false },
    async isAvailable() { return true; },
    async checkAvailability() { return { available: true }; },
    async listModels() { return []; },
    async listModes() { return []; },
    async getRuntimeInfo() { return { provider, version: 'synthetic', available: true }; },
    async resolveUsageLaunch() { return { command: provider, args: [], env: { HOME: process.env.HOME, [tokenEnv]: process.env[tokenEnv] } }; },
  });
  const paseoHome = process.env.PASEO_HOME || path.join(process.env.HOME, '.paseo');
  await mkdir(paseoHome, { recursive: true });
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
      claude: fakeClient('claude', 'CLAUDE_CODE_OAUTH_TOKEN'),
      codex: fakeClient('codex', 'CODEX_ACCESS_TOKEN'),
    },
  };
  const logger = createRootLogger({ level: 'silent' });
  daemon = await createPaseoDaemon(config, logger, { lazyTerminalWorker: true });
  await daemon.start();
  const target = daemon.getListenTarget();
  client = new DaemonClient({url:`ws://127.0.0.1:${target.port}/ws`,clientId:'test-usage-daemon',appVersion:'0.21.6'});
  await client.connect();
  const reports = await client.listUsageReports();
  const report=reports.reports.find(r=>r.sourceId==='buzz-hosted-codex');
  assert.equal(report?.report?.windows?.[0]?.usedPct,42);
  assert.equal(report.report.details[0].value,'Available');
  assert.equal(reports.reports.find(r=>r.sourceId==='buzz-hosted-claude')?.report?.problem?.status,403);
  await client.patchDaemonConfig({usage:{enabled:false}});
  await assert.rejects(client.listUsageReports(), /Usage is off/);
  await client.patchDaemonConfig({usage:{enabled:true}});
  assert.equal((await client.listUsageReports()).reports.some(r=>r.sourceId==='buzz-hosted-codex'), true);
  console.log('PASS full Paseo0.21.6 daemon/plugin/official-client usage flow with synthetic provider quota');
} finally {
 await client?.close(); await daemon?.stop(); await rm(dir,{recursive:true,force:true});
}
