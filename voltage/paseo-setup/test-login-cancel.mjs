import assert from 'node:assert/strict';
import { mkdtemp, rm } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { test } from 'node:test';
const load = createRequire(join(process.env.PASEO_TEST_PREFIX, 'package.json'));
const { build } = load('esbuild');
const deferred = () => { let resolve; const promise = new Promise(done => resolve = done); return { promise, resolve }; };

test('login cancellation fences preflight and post-exit cleanup continuations', async t => {
  const root = await mkdtemp(join(tmpdir(), 'buzz-login-races-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const output = join(root, 'server.mjs');
  await build({ entryPoints: [fileURLToPath(new URL('./server/setup.ts', import.meta.url))], outfile: output,
    bundle: true, platform: 'node', format: 'esm', define: { setTimeout: 'globalThis.__loginSetTimeout', clearTimeout: 'globalThis.__loginClearTimeout' }, nodePaths: [join(process.env.PASEO_TEST_PREFIX, 'node_modules')],
    plugins: [{ name: 'local-fixtures', setup(b) {
      b.onResolve({ filter: /^@getpaseo\/plugin$/ }, () => ({ path: 'plugin', namespace: 'fixture' }));
      b.onLoad({ filter: /.*/, namespace: 'fixture' }, () => ({ contents: 'export const defineRpc = x => x; export const defineSettings = x => x;' }));
      b.onResolve({ filter: /^\.\/buzz$/ }, () => ({ path: 'buzz', namespace: 'mock-buzz' }));
      b.onLoad({ filter: /.*/, namespace: 'mock-buzz' }, () => ({ contents: 'export const cleanupWarningPending = () => false; export const configured = () => true; export const runBuzz = (...args) => globalThis.__loginRun(...args); export const derivePublicKey = async () => "a".repeat(64); export const hostedOwner = () => null; export const runHostedBuzz = async () => { throw new Error("not hosted"); }; export const hostedManager = async () => { throw new Error("not hosted"); };' }));
    } }],
  });
  const previous = process.env.BUZZ_PRIVATE_KEY;
  process.env.BUZZ_PRIVATE_KEY = '1'.repeat(64);
  t.after(() => { if (previous === undefined) delete process.env.BUZZ_PRIVATE_KEY; else process.env.BUZZ_PRIVATE_KEY = previous; delete globalThis.__loginRun; delete globalThis.__loginSetTimeout; delete globalThis.__loginClearTimeout; });
  const { default: contribute } = await import(pathToFileURL(output).href);
  const target = { enabled: true, relay: 'wss://relay.example.invalid', manager: '5555555555555555555555555555555555555555555555555555555555555555', bundleDirectory: root };
  for (const phase of ['preflight', 'cleanup', 'expiry']) {
    const handlers = new Map();
    const release = deferred(); const entered = deferred();
    let hold = false; let loginCalls = 0; let expiry;
    globalThis.__loginSetTimeout = (callback, duration) => { if (duration === 10_000) return "access-deadline"; assert.equal(duration, 15 * 60_000); expiry = callback; return { unref() {} }; };
    globalThis.__loginClearTimeout = timer => { if (timer !== "access-deadline") expiry = undefined; };
    globalThis.__loginRun = async (args, input, timeout, signal) => {
      if (args[1] === 'renew-gateway') return { code: 1, stdout: '', stderr: '' };
      if (args[1] === 'onboarding') {
        if (hold && phase === 'preflight') { entered.resolve(); await new Promise((resolve, reject) => { signal.addEventListener('abort', () => reject(signal.reason), { once: true }); }); }
        return { code: 0, stdout: JSON.stringify({ channels: [], agents: [] }), stderr: '' };
      }
      if (args[1] === 'workspace') return { code: 0, stdout: '[]', stderr: '' };
      if (args[1] === 'profile') return { code: 1, stdout: '', stderr: '' };
      assert.equal(args[1], 'login'); loginCalls++;
      // The child has returned synthetic bytes, but runBuzz's finally cleanup
      // is still pending. Cancellation must fence this continuation too.
      entered.resolve(); if (phase !== "expiry") await release.promise;
      return { code: 0, stdout: JSON.stringify({ auth_mode: 'chatgpt', tokens: { id_token: 'SYNTHETIC_ID', access_token: 'SYNTHETIC_ACCESS', refresh_token: 'SYNTHETIC_REFRESH', account_id: 'SYNTHETIC_ACCOUNT' } }), stderr: '' };
    };
    const dispose = contribute({ registerSettings: () => ({ subscribe: () => () => {}, read: async () => ({ status: 'ready', values: target }) }), handle: (rpc, fn) => handlers.set(rpc.name, fn) });
    const call = (name, input = {}) => handlers.get('setup.' + name)(input);
    await call('access'); const before = await call('status'); hold = true;
    await call('start', { operation: 'login', targetRevision: before.targetRevision });
    await entered.promise;
    if (phase === 'expiry') {
      await new Promise(done => setImmediate(done));
      assert.equal(typeof expiry, 'function');
      expiry(); // No status call between login completion and expiry.
      assert.equal((await call('status')).loginReady, false);
      await call('start', { operation: 'login', targetRevision: before.targetRevision });
      await new Promise(done => setImmediate(done));
      const staleExpiry = expiry;
      await call('start', { operation: 'login', targetRevision: before.targetRevision });
      await new Promise(done => setImmediate(done));
      const replacementExpiry = expiry;
      assert.notEqual(staleExpiry, replacementExpiry);
      staleExpiry();
      assert.equal(expiry, replacementExpiry);
      assert.equal((await call('status')).loginReady, true);
      dispose(); // Dispose while a pending login and its timer are active.
      assert.equal(expiry, undefined);
      assert.equal((await call('status')).loginReady, false);
      continue;
    }
    const running = await call('status');
    assert.equal(running.loginRunning, true);
    await call('cancel', { targetRevision: running.targetRevision, loginId: running.loginId });
    if (phase === "cleanup") release.resolve();
    for (let index = 0; index < 50; index++) { await new Promise(done => setImmediate(done)); if (!(await call('status')).loginRunning) break; }
    const after = await call('status');
    assert.equal(after.loginReady, false, phase);
    assert.equal(after.loginRunning, false, phase);
    assert.match(after.job.message, /cancelled/);
    assert.equal(loginCalls, phase === 'preflight' ? 0 : 1);
    dispose();
  }
});


test('consent never follows a replacement login when a poll misses the transition', async t => {
  const root = await mkdtemp(join(tmpdir(), 'buzz-consent-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const output = join(root, 'consent.mjs');
  await build({ entryPoints: [fileURLToPath(new URL('./shared/login-consent.ts', import.meta.url))], outfile: output, bundle: true, platform: 'node', format: 'esm' });
  const { loginConsent } = await import(pathToFileURL(output).href);
  assert.equal(loginConsent(true, 'login-A', 'login-A'), true);
  assert.equal(loginConsent(true, 'login-B', 'login-A'), false);
  assert.equal(loginConsent(false, 'login-A', 'login-A'), false);
  assert.equal(loginConsent(true, null, null), false);
});

test('Apply never acknowledges cancellation before durable CLI preparation', async t => {
  const root = await mkdtemp(join(tmpdir(), 'buzz-prepare-race-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const output = join(root, 'prepare-server.mjs');
  await build({ entryPoints: [fileURLToPath(new URL('./server/setup.ts', import.meta.url))], outfile: output, bundle: true, platform: 'node', format: 'esm', nodePaths: [join(process.env.PASEO_TEST_PREFIX, 'node_modules')], plugins: [{ name: 'prepare-fixture', setup(b) {
    b.onResolve({ filter: /^@getpaseo\/plugin$/ }, () => ({ path: 'plugin', namespace: 'fixture' }));
    b.onLoad({ filter: /.*/, namespace: 'fixture' }, () => ({ contents: 'export const defineRpc=x=>x; export const defineSettings=x=>x;' }));
    b.onResolve({ filter: /^\.\/buzz$/ }, () => ({ path: 'buzz', namespace: 'fixture-buzz' }));
    b.onLoad({ filter: /.*/, namespace: 'fixture-buzz' }, () => ({ contents: 'export const cleanupWarningPending = () => false; export const configured=()=>true; export const runBuzz=(...args)=>globalThis.__prepareRun(...args); export const derivePublicKey=async()=>"a".repeat(64); export const hostedOwner=()=>null; export const runHostedBuzz=async()=>{ throw new Error("not hosted"); }; export const hostedManager=async()=>{ throw new Error("not hosted"); };' }));
  } }] });
  const entered = deferred(); let applied = 0; let acknowledged = false;
  globalThis.__prepareRun = async (args, input, timeout, signal) => {
    if (args[1] === 'renew-gateway') return { code: 1, stdout: '', stderr: '' };
    if (args[1] === 'onboarding') return { code: 0, stdout: JSON.stringify({ channels: [], agents: [] }), stderr: '' };
    if (args[1] === 'profile') return { code: 1, stdout: '', stderr: '' };
    if (args[1] === 'workspace') return { code: 0, stdout: '[]', stderr: '' };
    if (args.includes('apply')) { applied++; throw Error('unexpected dispatch'); }
    assert.ok(args.includes('prepare'));
    entered.resolve();
    await new Promise((resolve,reject) => signal.addEventListener('abort', () => reject(signal.reason), { once: true }));
  };
  t.after(() => delete globalThis.__prepareRun);
  const handlers = new Map();
  const { default: contribute } = await import(pathToFileURL(output).href);
  const dispose = contribute({ registerSettings: () => ({ subscribe: () => () => {}, read: async () => ({ status: 'ready', values: { enabled: true, relay: 'ws://127.0.0.1', manager: 'c'.repeat(64) } }) }), handle: (rpc,fn) => handlers.set(rpc.name,fn) });
  await handlers.get('setup.access')({});
  const status = await handlers.get('setup.status')({});
  const request = handlers.get('setup.agent-settings.apply')({ targetRevision: status.targetRevision, agent: 'a'.repeat(64), revision: 1 }).then(result => { acknowledged = result.accepted; return result; });
  await entered.promise;
  await assert.rejects(handlers.get('setup.agent-settings.read')({ targetRevision: status.targetRevision, agent: 'a'.repeat(64) }), /already running/);
  dispose();
  await assert.rejects(request, /not acknowledged/);
  assert.equal(acknowledged, false);
  assert.equal(applied, 0);
});
