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
} finally {
  client.close(); await once(client, "close");
  await new Promise(resolve => server.close(resolve));
}
