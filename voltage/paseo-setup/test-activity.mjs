import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createModel, UNKNOWN, LOST, MARKER_TTL_MS, inThread } from './server/activity-model.mjs';
const channel = 'c', root = 'r', agent = 'a'.repeat(64);
function fixture() {
  let time = Date.parse('2026-12-04T23:00:00Z');
  const model = createModel({ channel, root, now: () => time });
  const emit = (kind, seq, extra = {}) => model.accept({ type: 'frame', agent, event: { kind, seq, channelId: channel, turnId: 'turn1', startedAt: new Date(time - 1000).toISOString(), timestamp: new Date(time).toISOString(), payload: { threadRootEventId: root }, ...extra } });
  return { model, emit, row: () => model.snapshot().workItem.stations[0].agents[0], advance: n => { time += n; } };
}
test('unreadable agents remain visible with an explicit unknown reason', () => {
  const f = fixture(); f.model.roster([{ pubkey: agent, name: 'Builder' }]); f.model.accept({ type: 'ready' });
  assert.equal(f.row().state, 'unknown'); assert.equal(f.row().reason, UNKNOWN); assert.equal(f.row().root, root);
});
test('history and reconnect cannot revive stale working; fresh liveness can', () => {
  const f = fixture(); f.emit('turn_started', 1, { timestamp: '2026-12-04T22:59:00Z' }); assert.equal(f.row().state, 'unknown');
  f.model.accept({ type: 'ready' }); f.emit('turn_liveness', 2); assert.equal(f.row().state, 'working');
  f.model.lost(); assert.equal(f.row().state, 'unknown'); assert.equal(f.row().reason, LOST);
  f.advance(10000); f.model.reconnect(); f.model.accept({ type: 'ready' });
  f.emit('turn_liveness', 3, { timestamp: '2026-12-04T23:00:00Z' }); assert.equal(f.row().state, 'unknown');
  f.emit('turn_liveness', 4); assert.equal(f.row().state, 'working'); f.advance(30001); assert.equal(f.row().state, 'unknown');
});
test('completion stays stopped through duplicate and out of order events', () => {
  const f = fixture(); f.model.accept({ type: 'ready' }); f.emit('turn_started', 1); f.emit('turn_completed', 3);
  assert.equal(f.row().state, 'stopped'); f.emit('turn_liveness', 2); f.emit('turn_liveness', 4); assert.equal(f.row().state, 'stopped');
  f.model.lost(); assert.equal(f.row().state, 'unknown');
});
test('foreign channels and threads cannot create or update rows', () => {
  const f = fixture(); f.model.accept({ type: 'ready' }); f.emit('turn_started', 1, { channelId: 'other' }); assert.equal(f.row(), undefined);
  f.emit('turn_started', 1, { payload: { threadRootEventId: 'other' } }); assert.equal(f.row(), undefined);
  f.emit('turn_started', 1); f.emit('turn_completed', 2, { payload: { threadRootEventId: 'other' } }); assert.equal(f.row().state, 'working');
});
test('explicit human decision, completion, and resume; no generic blocker alarms', () => {
  const f = fixture(); f.model.accept({ type: 'ready' }); f.emit('turn_started', 1);
  const update = text => ({ params: { update: { sessionUpdate: 'agent_message_chunk', content: { text } } } });
  f.emit('acp_read', 2, { payload: update('Needs you: Choose the deployment region') });
  assert.equal(f.row().state, 'working');
  f.emit('turn_completed', 3); assert.equal(f.row().state, 'needs-you'); assert.equal(f.row().reason, 'Choose the deployment region');
  f.advance(1000); f.emit('turn_started', 4, { turnId: 'turn2' }); assert.equal(f.row().state, 'working');
  f.emit('acp_read', 5, { turnId: 'turn2', payload: update('Blocked: a test failed') }); assert.equal(f.row().state, 'working');
  f.emit('turn_completed', 6, { turnId: 'turn2' }); assert.equal(f.row().state, 'stopped');
  assert.ok(!JSON.stringify(f.model.snapshot()).includes('turnId'));
});

test('a fresh short turn before EOSE completes with the producer completion shape', () => {
  const f = fixture(); f.emit('turn_started', 1);
  f.emit('turn_completed', 2, { startedAt: undefined, payload: { duration_ms: 10 } });
  f.model.accept({ type: 'ready' }); assert.equal(f.row().state, 'stopped');
});
test('decision stop accepts a bound completion without startedAt or root', () => {
  const f = fixture(); f.model.accept({ type: 'ready' }); f.emit('turn_started', 1);
  f.emit('acp_read', 2, { payload: { params: { update: { sessionUpdate: 'agent_message_chunk', content: { text: 'Needs you: Pick a region' } } } } });
  f.emit('turn_completed', 3, { startedAt: undefined, payload: { duration_ms: 10 } });
  assert.equal(f.row().state, 'needs-you'); assert.equal(f.row().reason, 'Pick a region');
});

test('completion first cannot invent the missing thread binding or decision', () => {
  const f = fixture(); f.model.roster([{pubkey: agent, name: 'Builder'}]); f.model.accept({type: 'ready'});
  f.emit('turn_completed', 2, {startedAt: undefined, payload: {duration_ms: 10}});
  assert.equal(f.row().state, 'unknown'); assert.match(f.row().reason, /verified thread binding/);
});

test('a witnessed binding survives reconnect and recovers a fresh completion', () => {
  const f = fixture(); f.model.accept({type: 'ready'}); f.emit('turn_started', 1);
  f.model.lost(); f.advance(1000); f.model.reconnect(); f.model.accept({type: 'ready'});
  f.emit('turn_completed', 2, {startedAt: undefined, payload: {duration_ms: 10}});
  assert.equal(f.row().state, 'stopped');
});
test('unscoped and foreign completions cannot mutate an unbound roster row', () => {
  const f = fixture(); f.model.roster([{pubkey: agent, name: 'Builder'}]); f.model.accept({type: 'ready'});
  const before = f.model.snapshot();
  f.emit('turn_completed', 2, {startedAt: undefined, payload: {duration_ms: 10}});
  assert.deepEqual(f.model.snapshot(), before);
  f.emit('turn_completed', 3, {payload: {threadRootEventId: 'another'}});
  assert.deepEqual(f.model.snapshot(), before);
});
test('roster membership uses canonical NIP-10 markers and channel', () => {
  const selected = 'a'.repeat(64), other = 'b'.repeat(64);
  const member = tags => inThread({kind:9,id:other,tags:[['h','channel'],...tags]}, 'channel', selected);
  assert.equal(inThread({kind:9,id:selected,tags:[['h','channel']]}, 'channel', selected), true);
  assert.equal(member([['e', selected]]), false);
  assert.equal(member([['e', selected, '', 'root']]), false);
  assert.equal(member([['e', selected, '', 'reply']]), true);
  assert.equal(member([['e', selected, '', 'root'],['e',other,'','reply']]), true);
  assert.equal(member([['e',other,'','root'],['e',other,'','reply'],['e',selected]]), false);
  assert.equal(member([['e',selected,'','root'],['e','bad','','reply']]), false);
  assert.equal(member([['e',selected,'','root'],['e',other,'','root'],['e',other,'','reply']]), false);
  assert.equal(inThread({kind:9,id:selected,tags:[['h','foreign']]}, 'channel', selected), false);
});

test('a signed binding witnessed before EOSE survives loss and recovers completion', () => {
  const f = fixture(); f.emit('turn_started', 1);
  assert.equal(f.row().state, 'unknown');
  f.model.lost(); f.advance(1000); f.model.reconnect(); f.model.accept({type: 'ready'});
  f.emit('turn_completed', 2, {startedAt: undefined, payload: {duration_ms:10}});
  assert.equal(f.row().state, 'stopped');
});
// Public workspaces (voltage/paseo-public-workspaces.md, section 8 "Agents panel").
test('agents panel: summaries for public owners, Unknown reasons, paused, and live lamps for own agents', () => {
  const f = fixture(); f.model.accept({ type: 'ready' });
  const other = 'b'.repeat(64), privateAgent = 'c'.repeat(64), stale = 'd'.repeat(64);
  const at = Math.floor(Date.parse('2026-12-04T23:00:00Z') / 1000) - 120;
  f.model.progress([
    { pubkey: other, name: 'Scout', state: 'working', reason: '', source: 'summary', at, text: 'Bisecting 12 commits' },
    { pubkey: privateAgent, name: 'Atlas', state: 'private', reason: 'owner keeps activity private', source: null, at: null, text: '' },
    { pubkey: stale, name: 'Probe', state: 'unknown', reason: 'no fresh progress', source: 'summary', at: at - 900, text: '' },
  ], null);
  f.emit('turn_started', 1);
  const rows = () => Object.fromEntries(f.model.snapshot().workItem.stations[0].agents.map(row => [row.name, [row.state, row.reason, row.source, row.at]]));
  assert.deepEqual(rows(), {
    aaaaaaaaaaaa: ['working', '', 'live', null],
    Scout: ['working', 'Bisecting 12 commits', 'summary', at],
    Atlas: ['unknown', 'Unknown: owner keeps activity private.', '', null],
    Probe: ['unknown', 'Unknown: no fresh progress', '', null],
  });
  f.model.progress([{ pubkey: other, name: 'Scout', state: 'working', reason: '', source: 'summary', at, text: 'x' }], { name: 'Avery' });
  assert.deepEqual(rows().Scout.slice(0, 2), ['paused', 'Paused by Avery']);
  assert.equal(rows().aaaaaaaaaaaa[2], 'live', 'own agents keep their live lamp');
});
// Decision 2: freshness is decided at every snapshot, not only when discovery reads the summaries.
test('agents panel: a working summary turns Unknown once older than 10 minutes, though discovery re-delivers the old reading', () => {
  const f = fixture(); f.model.accept({ type: 'ready' });
  const other = 'b'.repeat(64), quiet = 'e'.repeat(64);
  const at = Math.floor(Date.parse('2026-12-04T23:00:00Z') / 1000) - 30;
  f.model.progress([
    { pubkey: other, name: 'Scout', state: 'working', reason: '', source: 'summary', at, text: 'Bisecting' },
    { pubkey: quiet, name: 'Probe', state: 'needs-you', reason: '', source: 'summary', at, text: 'Pick a fix' },
  ], null);
  const rows = () => Object.fromEntries(f.model.snapshot().workItem.stations[0].agents.map(row => [row.name, [row.state, row.reason, row.source]]));
  assert.deepEqual(rows().Scout, ['working', 'Bisecting', 'summary']);
  // Discovery keeps running every 30 s and keeps the 30-second-old reading; the summary ages past 600 s.
  for (let n = 0; n < 20; n++) { f.advance(30_000); f.model.progress([
    { pubkey: other, name: 'Scout', state: 'working', reason: '', source: 'summary', at, text: 'Bisecting' },
  ], null); }
  assert.deepEqual(rows().Scout, ['unknown', 'Unknown: no fresh progress', '']);
});
test('agents panel: without a successful discovery for the marker TTL, every summary row is Unknown', () => {
  const f = fixture(); f.model.accept({ type: 'ready' });
  const other = 'b'.repeat(64), quiet = 'e'.repeat(64);
  const at = Math.floor(Date.parse('2026-12-04T23:00:00Z') / 1000) - 30;
  f.model.progress([
    { pubkey: other, name: 'Scout', state: 'working', reason: '', source: 'summary', at, text: 'Bisecting' },
    { pubkey: quiet, name: 'Probe', state: 'needs-you', reason: '', source: 'summary', at, text: 'Pick a fix' },
  ], null);
  const rows = () => Object.fromEntries(f.model.snapshot().workItem.stations[0].agents.map(row => [row.name, [row.state, row.reason, row.source]]));
  f.advance(MARKER_TTL_MS - 1000); f.model.discoveryFailed();
  assert.deepEqual([rows().Scout[0], rows().Probe[0]], ['working', 'needs-you'], 'one failed discovery keeps the answer within the TTL');
  // Discovery keeps failing for 20 minutes: progress() is never called again.
  f.advance(20 * 60_000); f.model.discoveryFailed();
  assert.deepEqual(rows(), {
    Scout: ['unknown', 'Unknown: no fresh progress', ''],
    Probe: ['unknown', 'Unknown: no fresh progress', ''],
  });
});
test('agents panel: a pause also expires after the marker TTL without a successful discovery', () => {
  const f = fixture(); f.model.accept({ type: 'ready' });
  const other = 'b'.repeat(64), quiet = 'e'.repeat(64);
  const at = Math.floor(Date.parse('2026-12-04T23:00:00Z') / 1000) - 30;
  // Scout has a summary; Probe is only on the roster, with no summary.
  f.model.roster([{ pubkey: quiet, name: 'Probe' }]);
  f.model.progress([{ pubkey: other, name: 'Scout', state: 'working', reason: '', source: 'summary', at, text: 'Bisecting' }], { name: 'Avery' });
  const rows = () => Object.fromEntries(f.model.snapshot().workItem.stations[0].agents.map(row => [row.name, [row.state, row.reason]]));
  assert.deepEqual(rows(), { Scout: ['paused', 'Paused by Avery'], Probe: ['paused', 'Paused by Avery'] });
  f.advance(MARKER_TTL_MS - 1000); f.model.discoveryFailed();
  assert.equal(rows().Probe[0], 'paused', 'one failed discovery keeps the pause within the TTL');
  // Discovery keeps failing: the thread may have been resumed, so no row still says who paused it.
  f.advance(20 * 60_000); f.model.discoveryFailed();
  assert.deepEqual(rows(), { Scout: ['unknown', 'Unknown: no fresh progress'], Probe: ['unknown', UNKNOWN] });
});
