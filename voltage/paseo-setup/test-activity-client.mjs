import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createRequire } from 'node:module';
import { mkdtemp, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
const load = createRequire(join(process.env.PASEO_TEST_PREFIX, 'package.json'));
const { build } = load('esbuild');
const React = load('react'), { create, act } = load('react-test-renderer');
const channel = '11111111-1111-4111-8111-111111111111';
const oldRoot = 'a'.repeat(64), newRoot = 'b'.repeat(64);
const link = root => `buzz://message?channel=${channel}&id=${root}`;
const snapshot = (root, name) => ({ notice: '', workItem: { id: root, channel, stations: [{ id: 'thread', agents: [{ pubkey: 'c'.repeat(64), name, state: 'working', reason: '', headline: 'Working', root }] }] } });

test('actual panel rejects late old-thread events before and after current data arrives', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'buzz-activity-client-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const sdk = { link: link(oldRoot), latest: null };
  globalThis.__activityClientFixture = sdk;
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  let rendered;
  t.after(async () => { if (rendered) await act(() => rendered.unmount()); delete globalThis.__activityClientFixture; delete globalThis.IS_REACT_ACT_ENVIRONMENT; });
  const output = join(dir, 'panel.cjs');
  await build({ entryPoints: [fileURLToPath(new URL('./client/activity.tsx', import.meta.url))], outfile: output, bundle: true, platform: 'node', format: 'cjs', jsx: 'automatic', nodePaths: [join(process.env.PASEO_TEST_PREFIX, 'node_modules')], plugins: [{ name: 'panel-host', setup(builder) {
    builder.onResolve({ filter: /^react(?:\/jsx-runtime)?$/ }, args => ({ path: load.resolve(args.path), external: true }));
    builder.onResolve({ filter: /^(react-native|@getpaseo\/plugin\/client(?:\/ui)?)$/ }, args => ({ path: args.path, namespace: 'host' }));
    builder.onLoad({ filter: /.*/, namespace: 'host' }, ({ path }) => ({ contents: path === 'react-native'
      ? 'export const Pressable="Pressable", Text="Text", View="View";'
      : path.endsWith('/ui') ? 'export const ScrollView="ScrollView";'
      : `export function useAgent(){return globalThis.__activityClientFixture.link;}
         export function useSubscription(_contract,_input,callback){globalThis.__activityClientFixture.latest=callback;return {status:'live'};}
         export function useTabState(){return [{compact:false},()=>{}];}` }));
  } }] });
  let Component;
  load(output).contributeActivity({ addAgentPanel(panel) { Component = panel.Component; return () => {}; }, addCommandCenterItem() { return () => {}; } });
  const props = { params: { agentId: 'paseo-agent' }, theme: { colors: { foreground: '#111', foregroundMuted: '#555', statusWarning: '#a60', statusSuccess: '#070', border: '#ddd' } }, workspaceId: 'workspace', tab: {} };
  await act(() => { rendered = create(React.createElement(Component, props)); });
  const text = () => JSON.stringify(rendered.toJSON());
  await act(() => sdk.latest(snapshot(oldRoot, 'Old thread agent')));
  assert.match(text(), /Old thread agent/);
  sdk.link = link(newRoot);
  await act(() => rendered.update(React.createElement(Component, { ...props })));
  assert.doesNotMatch(text(), /Old thread agent/, 'switch must hide the previous snapshot before new data');
  // Paseo 0.19.1, 0.20.2, and 0.21.1 route an old subscription through onEventRef.current
  // until passive cleanup; reproduce delivery through the latest render callback.
  await act(() => sdk.latest(snapshot(oldRoot, 'Late old-thread agent')));
  assert.doesNotMatch(text(), /Late old-thread agent/);
  await act(() => sdk.latest(snapshot(newRoot, 'Current thread agent')));
  assert.match(text(), /Current thread agent/);
  await act(() => sdk.latest(snapshot(oldRoot, 'Late old-thread agent')));
  assert.match(text(), /Current thread agent/, 'late data must not displace a current snapshot');
  assert.doesNotMatch(text(), /Late old-thread agent/);
});
