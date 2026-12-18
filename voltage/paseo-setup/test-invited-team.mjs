import assert from "node:assert/strict";
import { mkdtemp, readdir, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

const prefix = process.env.PASEO_TEST_PREFIX;
const load = createRequire(join(prefix, "package.json"));
const dir = await mkdtemp(join(tmpdir(), "invited-team-"));
after(() => rm(dir, { recursive: true, force: true }));
const outfile = join(dir, "server.cjs");
await load("esbuild").build({ entryPoints: [fileURLToPath(new URL("./server/invited-team.ts", import.meta.url))],
  outfile, bundle: true, platform: "node", nodePaths: [join(prefix, "node_modules")] });
const { registerInvitedTeams } = load(outfile);

for (const count of [0, 2, 3, 128, 129]) test("confirmed invitation with " + count + " agents", async () => {
  const channel = "11111111-1111-4111-8111-111111111111";
  const agents = Array.from({ length: count }, (_, i) => ({ pubkey: i.toString(16).padStart(64, "0"), name: "A" + i, channels: 0 }));
  const snapshot = { owner: "f".repeat(64), channels: [{ channel_id: channel, name: "Studio", type: "stream", private: true }],
    agents, pairs: [], warnings: [] };
  const calls = {}, writes = [];
  let can_post = true;
  const folder = join(dir, String(count));
  const install = () => registerInvitedTeams({ handle(contract, fn) {
    calls[contract.name] = async input => contract.output.parse(await fn(contract.input.parse({ targetRevision: "a", ...input })));
  } }, {
    sync: async () => {}, ready: () => true, running: () => false, setBusy() {}, revision: () => "a",
    async run(args, input) {
      const reply = value => ({ code: 0, stdout: JSON.stringify(value) });
      if (args[1] === "workspace") return reply({ workspaces: [], shared: [{ channel, can_post }] });
      if (args[2] === "show") return reply(snapshot);
      assert.equal(args[2], "join-private");
      const ids = JSON.parse(input).changes.map(change => change.agent);
      writes.push(ids);
      if (count === 3) return reply(writes.length === 1
        ? { confirmed: 1, unconfirmed: [ids[0]], retry: [ids[1]] }
        : { confirmed: 1, unconfirmed: [], retry: [] });
      return reply({ confirmed: ids.length - 1, retry: ids.slice(-1) });
    },
  }, () => "fixture", folder);
  install();
  const read = () => calls["setup.invited-teams"]({});
  const approve = (proposal, agents) => calls["setup.approve-team"]({ channel, revision: proposal.revision, agents });
  const [proposal] = await read();
  assert.equal(proposal.agents.length, count);
  await assert.rejects(readdir(folder), { code: "ENOENT" });
  can_post = false;
  await assert.rejects(approve(proposal, []));
  assert.deepEqual(await read(), []);
  can_post = true;
  const keys = agents.map(a => a.pubkey);
  if (count > 128) await assert.rejects(approve(proposal, keys));
  const selected = keys.slice(0, 128);
  await approve(proposal, selected);
  install();
  await assert.rejects(approve(proposal, selected));
  if (count === 3) {
    const [retry] = await read();
    assert.equal(retry.uncertain, true);
    assert.deepEqual(retry.unconfirmed, [keys[0]]);
    assert.deepEqual(retry.agents.map(a => a.pubkey), [keys[1]]);
    await assert.rejects(approve(retry, [keys[0]]));
    await approve(retry, [keys[1]]);
    install();
    const [pending] = await read();
    assert.deepEqual(pending.unconfirmed, [keys[0]]);
    assert.deepEqual(pending.agents, []);
    await assert.rejects(approve(pending, []));
    assert.deepEqual(writes, [selected, [keys[1]]]);
    return;
  }
  if (count) {
    const [retry] = await read();
    assert.deepEqual(retry.agents.map(a => a.pubkey), selected.slice(-1));
    await approve(retry, []);
  }
  assert.deepEqual(await read(), []);
  assert.deepEqual(writes, count ? [selected] : []);
});
