import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { recordTurn, recorded } from "./usage/server/ledger.mjs";
import { createRecordedSource } from "./usage/server/summary.mjs";
import { createHostedUsageSource } from "./usage/server/usage.mjs";
import { providerIdFor } from "./usage/server/work-accounts.mjs";

const env = { BUZZ_PASEO_OWNER: "a".repeat(64), BUZZ_USAGE_EPOCH: "one",
  CODEX_ACCESS_TOKEN: "at-profile", PASEO_HOME: await mkdtemp("/tmp/usage-ledger-") };
const accounts = ["a","b","c","d"].map((ch, i) => ({
  id: "wa_" + ch.repeat(26), alias: "Team", provider: ["codex","codex","claude","gemini"][i],
  token: "at-synthetic-" + ch,
}));
try {
  const now = Date.now();
  const write = (provider, turn, usage) => recordTurn({ id: "agent", provider }, turn, usage, env, now);
  const codex = (tokens, last) => ({ provider: "codex", session: "thread", tokens, last });
  write("codex", "1", codex(900, 50));
  write("codex", "1", codex(900, 50));
  write("codex", "2", codex(1000, 20));
  write("codex", "3", codex(300, 5));
  write("codex", "4", codex(1000, 20));
  const work = providerIdFor(accounts[0].id);
  write(work, "5", codex(1100, 20));
  write(work, "6", codex(1150, 25));
  write(providerIdFor(accounts[2].id), "7", { provider: "claude", tokens: 700, result: "unique" });
  write("claude", "8", { provider: "claude", tokens: 700, result: "unique" });
  write(providerIdFor(accounts[3].id), "9", { provider: "gemini", tokens: 80 });
  write("buzz-worker", "10", { provider: "gemini", tokens: 120 });
  assert.deepEqual(recorded(env, now + 86400001), []);
  assert.throws(() => recorded({ ...env, BUZZ_PASEO_OWNER: "b".repeat(64) }, now));
  const readAccounts = async () => accounts;
  const source = createRecordedSource({ env, readAccounts, readWorkers: async () => 120 });
  const snapshot = async () => Object.fromEntries((await source.fetch()).details.map(d => [d.id, d.value]));
  const values = await snapshot();
  assert.equal(values.total, "1,200");
  assert.equal(values.codex, "300");
  assert.equal(values["codex-profile"], "150");
  assert.equal(values["codex-other"], "100");
  assert.equal(values[work], "50");
  assert.equal(values[providerIdFor(accounts[1].id)], "Not recorded");
  assert.equal(values.claude, "700");
  assert.equal(values.gemini, "80");
  assert.equal(values.workers, "120");
  accounts[0].alias = "Renamed";
  assert.deepEqual(await snapshot(), values);
  const quota = createHostedUsageSource({env, readAccounts});
  const scope = {kind:"global", launch:{ command:"codex", args:[], env }};
  assert.equal((await quota.discover(scope)).length, 3);
  accounts[0].token = env.CODEX_ACCESS_TOKEN;
  const merged = await quota.discover(scope);
  assert.equal(merged.length, 2);
  assert.match(merged[0].label, /Profile \+ Work · Renamed/);
  assert.equal((await snapshot())["codex-profile"], "200");
  env.BUZZ_USAGE_EPOCH = "two";
  assert.equal((await snapshot())["codex-other"], "250");
  const missing = createRecordedSource({ env, readAccounts, readWorkers: async () => { throw Error("private"); }, readRows: () => [] });
  assert.equal((await missing.fetch()).details[0].value, "Not recorded");
  assert.equal(JSON.stringify(await missing.fetch()).includes("private"), false);
  console.log("PASS recorded usage reconciliation, refresh, counter replay, switching, aliases and isolation");
} finally { await rm(env.PASEO_HOME, {recursive:true, force:true}); }
