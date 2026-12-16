#!/usr/bin/env node
// Local-only acceptance journey through the real CLI, relay and PostgreSQL.
// First create an empty disposable buzz_approval_* database and start Redis.
// BUZZ_APPROVAL_DATABASE_URL=postgres://agent@127.0.0.1:55432/buzz_approval_local \
// REDIS_URL=redis://127.0.0.1:56379 node scripts/e2e-workflow-approvals.mjs
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { createRequire } from 'node:module';
import { openSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import os from 'node:os';
import { once } from 'node:events';
import path from 'node:path';
const require = createRequire(new URL('../web/package.json', import.meta.url));
const { generateSecretKey, getPublicKey, finalizeEvent } = require('nostr-tools');
const database = new URL(process.env.BUZZ_APPROVAL_DATABASE_URL);
assert.equal(database.hostname, '127.0.0.1');
assert.match(database.pathname, /^\/buzz_approval_[a-z0-9_]+$/);
const redis = new URL(process.env.REDIS_URL);
assert.equal(redis.hostname, '127.0.0.1');
const root = path.resolve(import.meta.dirname, '..');
const binaries = process.env.BUZZ_APPROVAL_BIN_DIR ?? path.join(root, 'target/debug');
const base = 'http://127.0.0.1:3039';
const owner = generateSecretKey(), decider = generateSecretKey(), stranger = generateSecretKey();
const relayKey = Buffer.from(generateSecretKey()).toString('hex');
const clean = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('BUZZ_') && !key.startsWith('RELAY_')));
const environment = { ...clean, DATABASE_URL: database.href, REDIS_URL: redis.href,
  BUZZ_RELAY_PRIVATE_KEY: relayKey, BUZZ_BIND_ADDR: '127.0.0.1:3039', RELAY_URL: 'ws://127.0.0.1:3039',
  BUZZ_RELAY_URL: base, BUZZ_HEALTH_PORT: '18089', BUZZ_METRICS_PORT: '19199',
  BUZZ_REQUIRE_AUTH_TOKEN: 'true', BUZZ_REQUIRE_RELAY_MEMBERSHIP: 'true', RELAY_OWNER_PUBKEY: getPublicKey(owner), BUZZ_AUDIT_ENABLED: 'false',
  BUZZ_GIT_CONFORMANCE_PROBE: 'false', BUZZ_NIP_FI_MODE: 'off', BUZZ_AUTO_MIGRATE: 'false', BUZZ_OUTPUT_FORMAT: 'json',
};
// Relocate only image install paths. The MCP operation parser and dispatch
// execute the production tools.mjs source against the actual built CLI.
const sdkAnchor = process.env.BUZZ_APPROVAL_MCP_SDK_ANCHOR ?? '/opt/buzz-runtimes/package.json';
const sdk = createRequire(sdkAnchor);
const { Client } = await import(pathToFileURL(sdk.resolve('@modelcontextprotocol/sdk/client/index.js')));
const { StdioClientTransport } = await import(pathToFileURL(sdk.resolve('@modelcontextprotocol/sdk/client/stdio.js')));
const scratch = mkdtempSync(path.join(os.tmpdir(), 'buzz-approval-mcp-'));
const toolsPath = path.join(scratch, 'tools.mjs');
writeFileSync(toolsPath, readFileSync(path.join(root, 'voltage/images/paseo-daemon/tools.mjs'), 'utf8')
  .replace('/usr/local/lib/node_modules/@getpaseo/server/package.json', sdkAnchor)
  .replaceAll('/usr/local/bin/buzz', path.join(binaries, 'buzz')));
const clients = new Map();
async function tool(key, name, operation, args = [], text) {
  const publicKey = getPublicKey(key);
  if (!clients.has(publicKey)) {
    const client = new Client({ name: 'local-approval-journey', version: '1' });
    await client.connect(new StdioClientTransport({ command: process.execPath, args: [toolsPath],
      env: { ...environment, BUZZ_PRIVATE_KEY: Buffer.from(key).toString('hex') } }));
    clients.set(publicKey, client);
  }
  const result = await clients.get(publicKey).callTool({ name, arguments: { operation, arguments: args, ...(text === undefined ? {} : { text }) } });
  assert.notEqual(result.isError, true, JSON.stringify(result));
  return JSON.parse(result.content[0].text);
}
const evidence = (phase, values = {}) => console.log(JSON.stringify({ time: new Date().toISOString(), phase, ...values }));
const cli = (key, args, input) => {
  const result = spawnSync(path.join(binaries, 'buzz'), args, { encoding: 'utf8', input,
    env: { ...environment, BUZZ_PRIVATE_KEY: Buffer.from(key).toString('hex') } });
  assert.equal(result.status, 0, `${args.slice(0, 2).join(' ')}: ${result.stderr}`);
  const value = JSON.parse(result.stdout);
  assert.notEqual(value.accepted, false, JSON.stringify(value));
  return value;
};
const sign = (key, kind, tags, content = '') => finalizeEvent({ kind, tags, content, created_at: Math.floor(Date.now() / 1000) }, key);
async function submit(key, event, route = '/events') {
  const body = JSON.stringify(event), url = `${base}${route}`;
  const auth = sign(key, 27235, [['u', url], ['method', 'POST'], ['payload', createHash('sha256').update(body).digest('hex')], ['nonce', randomUUID()]]);
  const response = await fetch(url, { method: 'POST', body, headers: { 'Content-Type': 'application/json', Authorization: `Nostr ${Buffer.from(JSON.stringify(auth)).toString('base64')}` } });
  return { status: response.status, body: await response.json() };
}
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(check, seconds = 20) {
  const deadline = Date.now() + seconds * 1000;
  while (Date.now() < deadline) { const value = await check(); if (value) return value; await pause(1100); }
  throw new Error('local approval journey timed out');
}
let relay;
async function start() {
  const fd = openSync('/tmp/buzz-approval-local-relay.log', 'a');
  relay = spawn(path.join(binaries, 'buzz-relay'), [], { env: environment, stdio: ['ignore', fd, fd] });
  await until(async () => { try { return (await fetch(`${base}/health`)).ok; } catch { return false; } });
}
async function stop() {
  if (!relay || relay.exitCode !== null) return;
  const exited = once(relay, 'exit'); relay.kill('SIGTERM');
  const timeout = setTimeout(() => relay.kill('SIGKILL'), 35000);
  try { await exited; } finally { clearTimeout(timeout); }
}
async function history(workflow) { const result = await tool(decider, 'buzz_read', 'workflows_runs', ['--workflow', workflow]); assert.ok(Array.isArray(result.runs), JSON.stringify(result)); return result.runs; }
async function waiting(workflow, seconds) {
  return until(async () => (await history(workflow)).find(run => run.status === 'waiting_approval'), seconds);
}
async function createScenario(trigger, label, threaded = false, approver = getPublicKey(decider)) {
  const channel = cli(owner, ['channels', 'create', '--name', `approval-${label}-${randomUUID()}`, '--type', 'stream', '--visibility', 'open']).channel_id;
  for (const key of [decider, stranger]) cli(owner, ['channels', 'add-member', '--channel', channel, '--pubkey', getPublicKey(key), '--role', 'member']);
  const text = `released-${label}-${randomUUID()}`;
  const definition = { name: label, trigger, steps: [
    { id: 'gate', action: 'request_approval', from: approver, message: `Approve ${label}?`, timeout: '1h' },
    { id: 'release', action: 'send_message', text, reply_in_thread: threaded },
  ] };
  const workflow = (await tool(decider, 'buzz_write', 'workflow_create', ['--channel', channel], JSON.stringify(definition))).workflow_id;
  return { channel, workflow, text, definition };
}
try {
  const migrate = spawnSync(path.join(binaries, 'buzz-admin'), ['migrate'], { env: environment, encoding: 'utf8' });
  assert.equal(migrate.status, 0, migrate.stderr);
  const seed = spawnSync('psql', [database.href, '-v', 'ON_ERROR_STOP=1', '-c', "INSERT INTO communities(host) VALUES ('127.0.0.1:3039') ON CONFLICT (lower(host)) DO NOTHING"], { encoding: 'utf8' });
  assert.equal(seed.status, 0, seed.stderr);
  await start();
  for (const key of [decider, stranger]) {
    const admission = spawnSync(path.join(binaries, 'buzz-admin'), ['add-member', '--pubkey', getPublicKey(key)], { env: environment, encoding: 'utf8' });
    assert.equal(admission.status, 0, admission.stderr);
  }
  const grant = cli(owner, ['gateway', 'grant', getPublicKey(decider), '--expires', '1h']);
  evidence('manual-local-gateway-grant', { owner: getPublicKey(owner), gateway: getPublicKey(decider), grant_event: grant.event_id, manager_enrolled: false });
  for (const kind of ['schedule', 'integration']) {
    const scenario = await createScenario(kind === 'schedule' ? { on: 'schedule', cron: '* * * * *' }
      : { on: 'integration_event', source: 'github', action: 'pull_request.opened', authors: [getPublicKey(owner)] }, kind, kind === 'integration');
    let origin;
    if (kind === 'integration') {
      const rootEvent = sign(owner, 9, [['h', scenario.channel], ['ext-source', 'github'], ['ext-thread', randomUUID()]], 'External thread');
      assert.equal((await submit(owner, rootEvent)).body.accepted, true);
      const occurrence = sign(owner, 9, [['h', scenario.channel], ['e', rootEvent.id, '', 'root'], ['e', rootEvent.id, '', 'reply'], ['ext-source', 'github'], ['ext-action', 'pull_request.opened']], 'Trusted integration occurrence');
      assert.equal((await submit(owner, occurrence)).body.accepted, true); origin = occurrence.id;
    }
    const run = await waiting(scenario.workflow, 85);
    const reference = run.approvals[0].approval_ref;
    assert.equal(run.waiting_for.message, `Approve ${kind}?`);
    assert.equal(run.needs_attention, false);
    assert.equal(cli(owner, ['messages', 'get', '--channel', scenario.channel, '--limit', '100']).some(event => event.content === scenario.text), false);
    evidence('stopped-before-gated-action', { kind, channel: scenario.channel, workflow: scenario.workflow, run: run.id, approval_ref: reference, waiting_for: run.waiting_for, needed_decision: run.approvals[0], origin });
    await stop(); await start();
    assert.equal((await waiting(scenario.workflow)).id, run.id);
    evidence('waiting-survived-relay-restart', { run: run.id });
    const unauthorized = await submit(stranger, sign(stranger, 46030, [['d', reference]], 'Unauthorized grant'));
    assert.notEqual(unauthorized.body.accepted, true);
    const granted = kind === 'schedule';
    const decided = await tool(decider, 'buzz_write', 'workflow_decide', ['--approval-ref', reference, '--approved', String(granted), '--note', granted ? 'Approved' : 'Denied']);
    assert.equal(decided.accepted, true);
    const decision = (await submit(decider, [{ kinds: [46030, 46031], ids: [decided.event_id] }], '/query')).body[0];
    assert.equal(decision.id, decided.event_id);
    assert.equal((await submit(decider, decision)).body.accepted, true);
    const finished = await until(async () => (await history(scenario.workflow)).find(item => item.id === run.id && item.status === (granted ? 'completed' : 'cancelled')));
    const recorded = finished.approvals.find(approval => approval.approval_ref === reference);
    assert.equal(recorded.status, granted ? 'granted' : 'denied');
    assert.equal(recorded.approver_pubkey, getPublicKey(decider));
    assert.equal(recorded.note, granted ? 'Approved' : 'Denied');
    const messages = cli(owner, ['messages', 'get', '--channel', scenario.channel, '--limit', '100']);
    assert.equal(messages.filter(event => event.content === scenario.text).length, granted ? 1 : 0);
    if (origin) assert.equal(finished.trigger_event_id, origin);
    const changedDecision = await submit(decider, sign(decider, granted ? 46031 : 46030, [['d', reference]], 'Conflicting retry'));
    assert.notEqual(changedDecision.body.accepted, true);
    evidence(granted ? 'authorized-grant-once-with-retry' : 'authorized-deny-with-retry', { channel: scenario.channel, workflow: scenario.workflow, run: run.id, status: finished.status, decision: decision.id, approver: getPublicKey(decider), recorded_decision: recorded, origin });
    cli(decider, ['workflows', 'update', '--channel', scenario.channel, '--workflow', scenario.workflow,
      '--yaml', JSON.stringify({ ...scenario.definition, enabled: false })]);
  }
  const ownerOnly = await createScenario({ on: 'message_posted' }, 'owner-only', false, getPublicKey(owner));
  cli(owner, ['messages', 'send', '--channel', ownerOnly.channel, '--content', 'Owner-only gate']);
  const ownerRun = await waiting(ownerOnly.workflow);
  const ownerRef = ownerRun.approvals[0].approval_ref;
  const refused = await clients.get(getPublicKey(decider)).callTool({ name: 'buzz_write', arguments: {
    operation: 'workflow_decide', arguments: ['--approval-ref', ownerRef, '--approved', 'true'],
  } });
  assert.equal(refused.isError, true);
  assert.equal((await waiting(ownerOnly.workflow)).id, ownerRun.id);
  evidence('gateway-refused-owner-only-gate', { run: ownerRun.id, designated: getPublicKey(owner), signer: getPublicKey(decider) });
  const ownerDecision = await tool(owner, 'buzz_write', 'workflow_decide', ['--approval-ref', ownerRef, '--approved', 'false']);
  assert.equal(ownerDecision.accepted, true);
  evidence('owner-denied-own-gate', { run: ownerRun.id, signer: getPublicKey(owner), decision: ownerDecision.event_id });
  const any = await createScenario({ on: 'message_posted' }, 'any-approver', false, 'any');
  cli(owner, ['messages', 'send', '--channel', any.channel, '--content', 'Explicit any gate']);
  const anyRun = await waiting(any.workflow);
  const anyRef = anyRun.approvals[0].approval_ref;
  const anyDecision = await tool(decider, 'buzz_write', 'workflow_decide', ['--approval-ref', anyRef, '--approved', 'true', '--note', 'Explicit any decision']);
  const anyFinished = await until(async () => (await history(any.workflow)).find(run => run.id === anyRun.id && run.status === 'completed'));
  assert.equal(anyFinished.approvals[0].approver_pubkey, getPublicKey(decider));
  assert.equal(anyFinished.approvals[0].note, 'Explicit any decision');
  assert.equal(anyFinished.approvals[0].status, 'granted');
  evidence('terminal-any-decision-discovery', { run: anyRun.id, decision: anyDecision.event_id, signer: anyFinished.approvals[0].approver_pubkey, note: anyFinished.approvals[0].note });
  evidence('PASS-local-relay-approval-journey');
} finally { for (const client of clients.values()) await client.close(); await stop(); }
