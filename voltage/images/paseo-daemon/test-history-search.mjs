// Exercise the packaged assistant MCP server and CLI without a live relay.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";

const sdk = "/usr/local/lib/node_modules/@getpaseo/server/node_modules/@modelcontextprotocol/sdk/dist/esm";
const { Client } = await import(`${sdk}/client/index.js`);
const { StdioClientTransport } = await import(`${sdk}/client/stdio.js`);
const channel = "11111111-2222-4333-8444-555555555555";
const decision = { id: "d".repeat(64), created_at: 1700000000, content: "Use a staged rollout." };
const requests = [];
const relay = createServer(async (request, response) => {
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  requests.push({ path: request.url, filters: JSON.parse(Buffer.concat(chunks).toString()) });
  const scope = requests.length === 1 ? channel : "22222222-2222-4333-8444-555555555555";
  response.writeHead(200, { "Content-Type": "application/json" });
  response.end(JSON.stringify([{ ...decision, kind: 9, tags: [["h", scope]] }]));
});
relay.listen(0, "127.0.0.1");
await once(relay, "listening");
const client = new Client({ name: "history-search-test", version: "1" });
try {
  await client.connect(new StdioClientTransport({
    command: process.execPath, args: ["/usr/local/lib/paseo-buzz/tools.mjs"],
    env: {
      BUZZ_RELAY_URL: `http://127.0.0.1:${relay.address().port}`,
      BUZZ_PRIVATE_KEY: "a".repeat(64), BUZZ_PASEO_OWNER: "c".repeat(64),
      BUZZ_PASEO_RECORD_CHANNEL: channel,
    },
  }));
  const search = () => client.callTool({
    name: "buzz_read", arguments: { operation: "history_search", arguments: ["staged rollout"] },
  });
  const result = await search();
  assert.ok(!result.isError, JSON.stringify(result.content));
  assert.deepEqual(JSON.parse(result.content[0].text), [decision]);
  assert.equal(requests.length, 1);
  assert.equal(requests[0].path, "/query");
  assert.deepEqual(requests[0].filters, [{
    "#h": [channel], search: "staged rollout", limit: 5, kinds: [9, 40002, 45001, 45003],
  }]);
  const refused = await search();
  assert.equal(refused.isError, true);
  assert.match(refused.content[0].text, /different channel/);
  assert.ok(!JSON.stringify(refused).includes(decision.content));
} finally {
  relay.close();
  await client.close();
}
