import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

// Exercise the packaged binary, with synthetic credentials and no relay access.
const bridge = spawn('/usr/local/bin/buzz', ['acp-bridge', '--threads', '--owner', 'c'.repeat(64)], {
  env: { ...process.env, BUZZ_PRIVATE_KEY: '0'.repeat(63) + '1', BUZZ_RELAY_URL: 'wss://buzz.invalid', BUZZ_AUTH_TAG: '' },
  stdio: ['pipe', 'pipe', 'pipe'],
});
const pending = new Map();
const lines = createInterface({ input: bridge.stdout });
let bytes = 0;
let stderr = '';
const deadline = setTimeout(() => bridge.kill('SIGKILL'), 15000);
bridge.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(-4096); });
lines.on('line', line => {
  bytes += Buffer.byteLength(line);
  if (bytes > 65536) { bridge.kill('SIGKILL'); return; }
  try {
    const message = JSON.parse(line);
    const waiter = pending.get(message.id);
    if (waiter) { pending.delete(message.id); waiter.resolve(message); }
  } catch (error) {
    for (const waiter of pending.values()) waiter.reject(error);
    pending.clear();
    bridge.kill('SIGKILL');
  }
});
bridge.on('error', error => { for (const waiter of pending.values()) waiter.reject(error); });
bridge.on('exit', code => {
  for (const waiter of pending.values()) waiter.reject(new Error(`bridge exited ${code}: ${stderr}`));
  pending.clear();
});
function request(id, method, params) {
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    bridge.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
  });
}
try {
  const initialized = await request(1, 'initialize', { protocolVersion: 1, clientCapabilities: {} });
  assert.equal(initialized.result.protocolVersion, 1);
  const created = await request(2, 'session/new', { cwd: '/home/paseo', mcpServers: [] });
  assert.equal(typeof created.result?.sessionId, 'string', JSON.stringify(created));
  const prompted = await request(3, 'session/prompt', {
    sessionId: created.result.sessionId, prompt: [{ type: 'text', text: 'discovery routing contract' }],
  });
  assert.match(prompted.error?.message ?? '', /is not in a Paseo workspace/);
  assert.match(prompted.error.message, /nothing was posted/);
  console.log('PASS: real bridge discovery succeeds; first prompt reports no_channel');
} finally {
  clearTimeout(deadline);
  lines.close();
  bridge.kill('SIGKILL');
}
