// node test-usage-daemon.mjs /path/to/node_modules/@getpaseo/server
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { spawnSync } from 'node:child_process';
const root = path.resolve(process.argv[2]);
const load = relative => import(pathToFileURL(path.join(root, 'dist/server/server', relative)));
import { cp, mkdtemp, readFile, writeFile, rm } from 'node:fs/promises';
import assert from 'node:assert/strict';
if (process.env.BUZZ_USAGE_FIXTURE !== 'synthetic') {
  const home = await mkdtemp('/tmp/hosted-usage-home-');
  try {
    const child = spawnSync(process.execPath, [fileURLToPath(import.meta.url), root], {
      env: { PATH: process.env.PATH, HOME: home, CODEX_ACCESS_TOKEN: 'at-synthetic-fixture-only', CLAUDE_CODE_OAUTH_TOKEN:'synthetic-claude', BUZZ_USAGE_FIXTURE: 'synthetic' },
      stdio: 'inherit', timeout: 60000,
    });
    assert.equal(child.status, 0, 'isolated daemon fixture passes');
  } finally { await rm(home, { recursive: true, force: true }); }
  process.exit(0);
}
const { createTestPaseoDaemon } = await load('test-utils/paseo-daemon.js');
const { createTestAgentClients } = await load('test-utils/fake-agent-client.js');
const { DaemonClient } = await load('test-utils/daemon-client.js');
assert.equal(JSON.parse(await readFile(path.join(root, 'package.json'))).version, '0.19.1');
const dir = await mkdtemp('/tmp/hosted-usage-daemon-');
let daemon, client;
try {
  await cp(path.join(import.meta.dirname, 'usage'), dir, {recursive:true});
  const entry = dir+'/index.server.ts';
  await writeFile(entry,(await readFile(entry,'utf8')).replace('createHostedUsageSource()', 'createHostedUsageSource({read: async () => ({rateLimits:{primary:{usedPercent:42,windowDurationMins:300},credits:{hasCredits:true}}})})'));
  await writeFile(entry,(await readFile(entry,'utf8')).replace('createHostedClaudeUsageSource()', "createHostedClaudeUsageSource({read: async () => ({status:'unavailable',problem:{kind:'rejected',status:403,refreshedBy:'claude'}})})"));
  const agents = createTestAgentClients();
  agents.claude.resolveUsageLaunch = async () => ({command:'claude',args:[],env:{HOME:process.env.HOME,CLAUDE_CODE_OAUTH_TOKEN:process.env.CLAUDE_CODE_OAUTH_TOKEN}});
  agents.codex.resolveUsageLaunch = async () => ({command:'codex',args:[],env:{HOME:process.env.HOME,CODEX_ACCESS_TOKEN:process.env.CODEX_ACCESS_TOKEN}});
  daemon = await createTestPaseoDaemon({daemonVersion:'0.19.1',mcpEnabled:false,pluginsEnabled:true, agentClients:agents,plugins:{'buzz-hosted-usage':{source:'directory',path:dir,enabled:true}}});
  client = new DaemonClient({url:`ws://127.0.0.1:${daemon.port}/ws`,appVersion:'0.19.1'});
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
  console.log('PASS full Paseo0.19.1 daemon/plugin/official-client usage flow with synthetic provider quota');
} finally {
 await client?.close(); await daemon?.close(); await rm(dir,{recursive:true,force:true});
}
