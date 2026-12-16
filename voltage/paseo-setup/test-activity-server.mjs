import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createRequire } from 'node:module';
import { mkdtemp, writeFile, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';
const load = createRequire(join(process.env.PASEO_TEST_PREFIX, 'package.json'));
const { build } = load('esbuild');
const hidden = 'c'.repeat(64), intruder = 'd'.repeat(64);
const agent = 'a'.repeat(64), root = 'b'.repeat(64), channel = '11111111-1111-4111-8111-111111111111';
const threadLink = `buzz://message?channel=${channel}&id=${root}`;
const paseo = { agents: { ref() { return { timeline: { async refetch() { return { agent: { metadata: { 'buzz-channels.thread': threadLink } } }; } } }; } } };
async function fixture(t, scenario) {
  const dir = await mkdtemp(join(tmpdir(), 'buzz-activity-server-'));
  t.after(async () => { try { process.kill(Number(await readFile(join(dir, 'pid'), 'utf8')), 'SIGKILL'); } catch {} await rm(dir, { recursive: true, force: true }); });
  await build({ entryPoints: [fileURLToPath(new URL('./server/activity.ts', import.meta.url))], outfile: join(dir, 'server.mjs'), bundle: true, platform: 'node', format: 'esm', nodePaths: [join(process.env.PASEO_TEST_PREFIX, 'node_modules')] });
  const { registerActivity } = await import(pathToFileURL(join(dir, 'server.mjs')));
  await writeFile(join(dir, 'buzz'), `#!${process.execPath}
const fs = require('node:fs');
const args = process.argv.slice(2), scenario = ${JSON.stringify(scenario)};
const counter = ${JSON.stringify(join(dir, 'counter'))};
if (args.includes('messages')) {
 fs.writeFileSync(${JSON.stringify(join(dir, 'read-pid'))}, String(process.pid));
 process.on('SIGTERM', () => {});
 let n = 1; try { n += Number(fs.readFileSync(counter, 'utf8')); } catch {}
 fs.writeFileSync(counter, String(n));
 if (scenario === 'refresh' && n === 3) process.exit(1);
 setTimeout(() => console.log(JSON.stringify([{id:'${root}',kind:9,pubkey:'${agent}',tags:[['h','${channel}'],['p','${hidden}']]},{id:'${'e'.repeat(64)}',kind:9,pubkey:'${intruder}',tags:[['h','${channel}'],['e','${root}'],['e','${'f'.repeat(64)}','','root'],['e','${'f'.repeat(64)}','','reply']]}])), scenario === 'startup' ? 2500 : n === 2 ? 250 : 0);
} else if (args.includes('users')) console.log(JSON.stringify([{pubkey:'${agent}',bot:true,name:'Builder'},{pubkey:'${hidden}',bot:true,name:'Unavailable agent'},{pubkey:'${intruder}',bot:true,name:'Other thread agent'}]));
else {
 fs.writeFileSync(${JSON.stringify(join(dir, 'pid'))}, String(process.pid));
 const startedAt = new Date().toISOString(); let seq = 0;
 const frame = (kind, payload, completion = false) => console.log(JSON.stringify({type:'frame',agent:'${agent}',event:{kind,seq:++seq,channelId:'${channel}',turnId:'t',timestamp:new Date().toISOString(),...(!completion ? {startedAt} : {}),payload}}));
 setTimeout(() => { frame('turn_started', {threadRootEventId:'${root}',secret:'RAW_TRANSCRIPT_SENTINEL'});
 if (scenario === 'startup') {
  frame('acp_read', {params:{update:{sessionUpdate:'agent_message_chunk',content:{text:'Needs you: Pick the region'}}}});
  frame('turn_completed', {duration_ms:10}, true);
 }
 console.log(JSON.stringify({type:'ready'})); }, 150);
 setInterval(() => { if (scenario === 'refresh') frame('turn_liveness', {threadRootEventId:'${root}'}); }, 20);
}
`, { mode: 0o700 });
  const previous = process.env.PATH; process.env.PATH = `${dir}:${previous}`;
  t.after(() => { process.env.PATH = previous; });
  let handle;
  registerActivity({ handle(_contract, handler) { handle = handler; } }, { intervalMs: 20, discoveryTicks: 2 });
  return { dir, handle };
}

test('startup short turn survives slow discovery and pre-EOSE completion; abort kills observer', { timeout: 8000 }, async t => {
  const { dir, handle } = await fixture(t, 'startup');
  const stopping = new AbortController(), snapshots = [], started = Date.now();
  await handle({ agentId: 'session', threadLink }, { paseo, signal: stopping.signal, async push(snapshot) {
    snapshots.push(snapshot);
    if (snapshot.workItem.stations[0].agents[0]?.state === 'needs-you') stopping.abort();
  } });
  assert.ok(Date.now() - started < 2000, 'discovery must not delay observer delivery');
  assert.ok(snapshots.some(s => s.workItem.stations[0].agents[0]?.reason === 'Pick the region'));
  assert.ok(!JSON.stringify(snapshots).includes('RAW_TRANSCRIPT_SENTINEL'));
  const pid = Number(await readFile(join(dir, 'pid'), 'utf8'));
  assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
  const readPid = Number(await readFile(join(dir, 'read-pid'), 'utf8'));
  assert.throws(() => process.kill(readPid, 0), { code: 'ESRCH' });
  await assert.rejects(handle({ agentId: 'session', threadLink: '' }, { paseo, signal: new AbortController().signal, push() {} }), /Thread changed/);
});

test('slow and failed periodic discovery preserve live observer and last roster', { timeout: 8000 }, async t => {
  const { handle } = await fixture(t, 'refresh');
  const stopping = new AbortController(), snapshots = [];
  await handle({ agentId: 'session', threadLink }, { paseo, signal: stopping.signal, async push(snapshot) {
    snapshots.push(snapshot);
    if (snapshot.notice.includes('discovery unavailable') && snapshot.workItem.stations[0].agents[0]?.state === 'working') stopping.abort();
  } });
  assert.ok(snapshots.filter(s => s.workItem.stations[0].agents[0]?.state === 'working').length >= 5);
  const failed = snapshots.find(s => s.notice.includes('discovery unavailable'));
  assert.ok(failed);
  const unseen = failed.workItem.stations[0].agents.find(row => row.pubkey === hidden);
  assert.ok(unseen); assert.equal(unseen.state, 'unknown'); assert.ok(unseen.reason);
  assert.equal(unseen.root, root);
  assert.ok(!JSON.stringify(snapshots).includes(intruder));
});

// Public workspaces: the panel's reader rule through the CLI (Decision 2, Decision 5).
test('thread progress: public, private and unverified summaries, and a person stop that wins a tie', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'buzz-progress-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await build({ entryPoints: [fileURLToPath(new URL('./server/activity.ts', import.meta.url))], outfile: join(dir, 'server.mjs'), bundle: true, platform: 'node', format: 'esm', nodePaths: [join(process.env.PASEO_TEST_PREFIX, 'node_modules')] });
  const { threadProgress } = await import(pathToFileURL(join(dir, 'server.mjs')));
  const hex = n => n.toString(16).padStart(64, '0');
  const now = 2_000_000, auth = ['auth', hex(900), '', 'f'.repeat(128)];
  const summary = (id, pubkey, at) => ({ id: hex(id), pubkey, kind: 9, created_at: at, content: 'Bisecting', tags: [['h', channel], ['e', root, '', 'root'], auth, ['buzz-progress', '1', 'working', '']] });
  const control = (id, pubkey, at, action, extra = []) => ({ id: hex(id), pubkey, kind: 9, created_at: at, content: '/x', tags: [['h', channel], ['e', root, '', 'root'], ['buzz-thread-control', '1', action], ...extra] });
  const [pub, priv, forged, person] = [hex(1), hex(2), hex(3), hex(4)];
  const events = [summary(11, pub, now - 30), summary(12, priv, now - 30), summary(13, forged, now - 30),
    control(14, person, now - 10, 'stop'), control(15, person, now - 10, 'resume'), control(16, pub, now - 5, 'resume', [auth]),
    // Newer resumes that fail the human test: an attested agent without its auth tag, and a key without a profile.
    control(17, pub, now - 4, 'resume'), control(18, hex(5), now - 3, 'resume')];
  const calls = [];
  const reader = async args => {
    calls.push(args.join(' '));
    if (args[1] === 'speakers') return [{ id: hex(11), agent: true, owner: hex(21) }, { id: hex(12), agent: true, owner: hex(22) }, { id: hex(13), agent: false }];
    if (args[1] === 'workspace') return { channel, owners: [{ owner: hex(21), public: true }, { owner: hex(22), public: false }] };
    if (args[1] === 'channel-members') return members;
    throw new Error(args.join(' '));
  };
  // `buzz paseo channel-members show`: the person is a direct community member; Scout and hex(5) are agents.
  const roster = keys => ({ community_known: true, channels: [{ channel_id: channel, members: keys.map(pubkey => ({ pubkey, role: 'member' })) }] });
  const members = { ...roster([person, pub, hex(5)]), identities: [{ pubkey: person, class: 'person', community: true },
    { pubkey: pub, class: 'agent', owner: hex(21), community: true }, { pubkey: hex(5), class: 'agent', owner: hex(21), community: true }] };
  const profiles = [{ pubkey: person, name: 'Sam' }, { pubkey: pub, bot: true, name: 'Scout' }];
  const result = await threadProgress(events, profiles, channel, root, new AbortController().signal, reader, () => now * 1000);
  assert.deepEqual(Object.fromEntries(result.agents.map(row => [row.pubkey, row.state])), { [pub]: 'working', [priv]: 'private', [forged]: 'unknown' });
  assert.deepEqual(result.pause, { name: 'Sam' });
  // A failed marker read is private, and answers are cached: no second speaker call.
  const failing = async args => { if (args[1] === 'workspace') throw new Error('down'); return reader(args); };
  const later = await threadProgress(events, profiles, channel, root, new AbortController().signal, failing, () => (now + 61) * 1000);
  assert.equal(later.agents.find(row => row.pubkey === pub).state, 'private');
  assert.equal(calls.filter(call => call.includes('speakers')).length, 1);
});

test('thread progress: an agent\'s /stop without auth, a bot flag or the bot role does not pause; a failed member read fails closed', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'buzz-progress-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await build({ entryPoints: [fileURLToPath(new URL('./server/activity.ts', import.meta.url))], outfile: join(dir, 'server.mjs'), bundle: true, platform: 'node', format: 'esm', nodePaths: [join(process.env.PASEO_TEST_PREFIX, 'node_modules')] });
  const { threadProgress } = await import(pathToFileURL(join(dir, 'server.mjs')));
  const hex = n => n.toString(16).padStart(64, '0');
  const now = 3_000_000, [agentKey, person] = [hex(31), hex(32)];
  const stop = (id, pubkey) => ({ id: hex(id), pubkey, kind: 9, created_at: now - 10, content: '/stop', tags: [['h', channel], ['e', root, '', 'root'], ['buzz-thread-control', '1', 'stop']] });
  // The agent's profile has no `bot` flag and its channel role is `member`; only the CLI's class says agent.
  const profiles = [{ pubkey: agentKey, name: 'Probe' }, { pubkey: person, name: 'Sam' }];
  const show = cls => ({ community_known: true, channels: [{ channel_id: channel, members: [{ pubkey: agentKey, role: 'member' }, { pubkey: person, role: 'member' }] }],
    identities: [{ pubkey: agentKey, class: cls, community: true }, { pubkey: person, class: 'person', community: true }] });
  let members = show('agent');
  const reader = async args => {
    if (args[1] === 'channel-members') { if (members === null) throw new Error('down'); return members; }
    throw new Error(args.join(' '));
  };
  const progress = events => threadProgress(events, profiles, channel, root, new AbortController().signal, reader, () => now * 1000);
  assert.equal((await progress([stop(41, agentKey)])).pause, null, 'an agent cannot pause');
  assert.deepEqual((await progress([stop(42, person)])).pause, { name: 'Sam' }, 'a member can');
  members = null;
  assert.equal((await progress([stop(43, person)])).pause, null, 'a failed member read shows no pause');
});

test('thread progress: one resume a minute per person, and a full thread read is complete only after its oldest second', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'buzz-progress-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await build({ entryPoints: [fileURLToPath(new URL('./server/activity.ts', import.meta.url))], outfile: join(dir, 'server.mjs'), bundle: true, platform: 'node', format: 'esm', nodePaths: [join(process.env.PASEO_TEST_PREFIX, 'node_modules')] });
  const { threadProgress, completeFrom } = await import(pathToFileURL(join(dir, 'server.mjs')));
  const hex = n => n.toString(16).padStart(64, '0');
  const now = 4_000_000, [sam, bea] = [hex(51), hex(52)];
  const control = (id, pubkey, at, action) => ({ id: hex(id), pubkey, kind: 9, created_at: at, content: '/x', tags: [['h', channel], ['e', root, '', 'root'], ['buzz-thread-control', '1', action]] });
  const profiles = [{ pubkey: sam, name: 'Sam' }, { pubkey: bea, name: 'Bea' }];
  const members = { community_known: true, channels: [{ channel_id: channel, members: [{ pubkey: sam, role: 'member' }, { pubkey: bea, role: 'member' }] }],
    identities: [{ pubkey: sam, class: 'person', community: true }, { pubkey: bea, class: 'person', community: true }] };
  const reader = async args => { if (args[1] === 'channel-members') return members; throw new Error(args.join(' ')); };
  const progress = (events, from = 0) => threadProgress(events, profiles, channel, root, new AbortController().signal, reader, () => now * 1000, from);
  const base = [control(1, bea, now - 50, 'stop'), control(2, sam, now - 40, 'resume'), control(3, bea, now - 30, 'stop')];
  assert.deepEqual((await progress([...base, control(4, sam, now - 20, 'resume')])).pause, { name: 'Bea' }, "Sam's second resume within a minute");
  assert.equal((await progress([...base, control(4, bea, now - 20, 'resume')])).pause, null, "Bea's own resume");
  assert.deepEqual((await progress([...base, control(4, bea, now - 20, 'resume')], now - 30)).pause, { name: 'Bea' }, 'a read without the minute before it');
  const replies = n => Array.from({ length: n }, (_, i) => control(100 + i, sam, now - 1000 + i, 'resume'));
  assert.equal(completeFrom([{ id: root, created_at: 1 }, ...replies(199)], root), 0);
  assert.equal(completeFrom([{ id: root, created_at: 1 }, ...replies(200)], root), now - 1000 + 1);
});
