import { NODE, LAUNCHER } from "./usage/server/work-accounts.mjs";
import { createRecordedSource } from "./usage/server/summary.mjs";
import { createHostedClaudeUsageSource, readClaudeUsage } from "./usage/server/claude.mjs";
// Run against the supported published package, not a duplicate registry/handler:
// node test-usage-remote.mjs /path/to/node_modules/@getpaseo/server
import assert from "node:assert/strict";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { createRequire } from "node:module";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createHostedUsageSource } from "./usage/server/usage.mjs";
const root = path.resolve(process.argv[2]);
assert.equal(JSON.parse(await readFile(path.join(root, "package.json"))).version, "0.21.6");
const load = relative => import(pathToFileURL(path.join(root, "dist/server/server", relative)));
const { compileDirectoryPlugin } = await load("plugins/compiler.js");
const compiled = await compileDirectoryPlugin(path.resolve(import.meta.dirname, "usage"), "0.21.6");
assert.equal(compiled.manifest.id, "buzz-hosted-usage");
assert.equal(typeof compiled.serverBundle, "string");
const { UsageSourceRegistry } = await load("plugins/usage-sources/index.js");
const { UsageSession } = await load("session/usage/usage-session.js");
const require = createRequire(path.join(root, "package.json"));
const { WebSocketServer, WebSocket } = require("ws");
const env = { HOME: "/synthetic/home", CODEX_ACCESS_TOKEN: "at-synthetic-only" };
const launch = { command: "codex", args: [], env };
const logger = { warn() {}, error() {} };
let reading = { rateLimits: { primary: { usedPercent: 35, windowDurationMins: 300 } } };
const source = createHostedUsageSource({ env, epoch: "remote-fixture", read: async () => reading });
// Mirror PluginHost's provider-launch injection for global discovery.
const registry = new UsageSourceRegistry(Date.now, 300000, logger, {
  hasAgent: id => ["codex", "claude", "buzz"].includes(id),
  usageSession: id => ({ sessionKey: id, provider: id, env, launch }),
});
registry.register({ ...source, discover: scope => source.discover(scope.kind === "global" ? { ...scope, launch } : scope) });
const server = new WebSocketServer({ port: 0, host: "127.0.0.1" });
await once(server, "listening");
server.on("connection", socket => {
  const session = new UsageSession({ runtime: { listUsageReports: options => registry.listReports(options), listLegacyUsage: () => registry.listLegacyUsage() }, isEnabled: () => true, logger, emit: message => socket.send(JSON.stringify(message)) });
  socket.on("message", bytes => {
    const msg = JSON.parse(bytes.toString());
    if (msg.type === "usage.list_reports.request") void session.handleListReports(msg);
    else void session.handleLegacyList(msg);
  });
});
const client = new WebSocket(`ws://127.0.0.1:${server.address().port}`);
await once(client, "open");
let request = 0;
async function list(extra = {}, type = "usage.list_reports.request") {
  const requestId = `fixture-${++request}`;
  const updates = [];
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(Error("remote usage fixture timed out")), 3000);
    const receive = bytes => {
      const msg = JSON.parse(bytes.toString());
      if (msg.payload.requestId !== requestId) return;
      if (msg.type === "usage.list_reports.update") updates.push(msg.payload.report);
      else {
        clearTimeout(timer); client.off("message", receive);
        resolve({ updates, response: msg });
      }
    };
    client.on("message", receive);
    client.send(JSON.stringify({ type, requestId, ...extra }));
  });
}
try {
  const host = await list();
  assert.equal(host.response.payload.error, null);
  assert.equal(host.updates.length, 1);
  assert.equal(host.updates[0].report.windows[0].usedPct, 35);
  assert.equal((await list({ agentId: "codex" })).updates.length, 1);
  assert.equal((await list({ agentId: "claude" })).updates.length, 0);
  assert.equal((await list({ agentId: "buzz" })).updates.length, 0);
  assert.equal((await list({}, "provider.usage.list.request")).response.payload.providers[0].windows[0].usedPct, 35);
  reading = {};
  assert.equal((await list({ forceRefresh: true })).updates[0].report.status, "unavailable");
  registry.unregister(source.id);
  assert.equal((await list()).updates.length, 0);
  console.log("Paseo 0.21.6 remote usage: current/legacy protocol, host/native provider scoping and empty case passed");
  // The current and compatibility clients must both retain all logins.
  const accounts = ["a", "b", "c", "d"].map((ch, i) => ({
    id: "wa_" + ch.repeat(26), alias: i % 2 ? "Studio" : "Team",
    provider: i < 2 ? "codex" : "claude", token: "fixture-" + ch,
  }));
  const readAccounts = async () => accounts;
  const all = { ...env, CLAUDE_CODE_OAUTH_TOKEN: "synthetic-profile", BUZZ_USAGE_EPOCH: "fixture" };
  const codex = createHostedUsageSource({ env: all, readAccounts, read: async ({env}) => ({
    rateLimits: {primary: {usedPercent: env.CODEX_ACCESS_TOKEN === "fixture-a" ? 0 : 11,
      windowDurationMins: 300, resetsAt: 1800000000}},
  }) });
  const claude = createHostedClaudeUsageSource({ env: all, readAccounts, read: async ({token}) =>
    readClaudeUsage({ token, fetchApi: async () => new Response("", {
      status: token === "synthetic-profile" ? 429 : 403,
    }) }) });
  for (const collector of [codex, claude]) {
    registry.register({ ...collector, discover: scope => collector.discover({ ...scope,
      launch: {command: collector.provider, args: [], env: all} }) });
  }
  registry.register(createRecordedSource({ env: all, readAccounts, readWorkers: async () => 100,
    readRows: () => [
      { provider:"codex", account:"profile-fixture", tokens:500 },
      { provider:"claude", account:"wa-" + "c".repeat(26), tokens:400 },
    ] }));
  const current = (await list({ forceRefresh:true })).updates;
  const legacy = (await list({}, "provider.usage.list.request")).response.payload.providers;
  assert.equal(new Set(legacy.map(entry => entry.providerId)).size, 7);
  for (const reports of [current.map(entry => ({ ...entry.report, name:entry.sourceLabel })),
    legacy.map(entry => ({ ...entry, name:entry.displayName }))]) {
    assert.equal(reports.length, 7);
    assert.equal(new Set(reports.map(entry => entry.name)).size, 7);
    assert.deepEqual(reports.filter(r => r.name.startsWith("ChatGPT")).map(r => r.windows[0].usedPct).sort(), [0,11,11]);
    assert.equal(reports.find(r => r.name.includes("Recorded AI")).details[0].value, "1,000");
    assert.equal(reports.filter(r => r.name.startsWith("Claude") && r.status === "unavailable").length, 2);
    assert.equal(reports.filter(r => r.status === "error").length, 1);
  }
  const pinned = current.find(r => r.sourceId === "buzz-hosted-tokens");
  assert.equal((await list({ reportIds:[pinned.id], forceRefresh:true })).updates[0].report.details[0].value, "1,000");
  // Simulate a previously visited session that duplicates the profile.
  const workId = accounts[0].id;
  accounts[0].token = all.CODEX_ACCESS_TOKEN;
  registry.unregister(codex.id);
  registry.register({ ...codex, discover: scope => codex.discover(scope.kind === "global"
    ? { ...scope, launch: { command:"codex", args:[], env:all } }
    : { ...scope, launch:{command:NODE, args:[LAUNCHER, workId, "codex"], env:{HOME:all.HOME}} }) });
  const session = await list({agentId:"codex",forceRefresh:true});
  assert.equal(session.updates.length, 1);
  const after = (await list({forceRefresh:true})).updates.filter(r => r.sourceId === codex.id);
  assert.equal(after.length, 2);
  assert.ok(after.some(r => r.sourceLabel.includes("Profile + Work · Team")));
  console.log("PASS desktop + legacy mobile synthetic profile, work, quotas, failures, pin and refresh");
} finally {
  client.close(); await once(client, "close");
  await new Promise(resolve => server.close(resolve));
}
