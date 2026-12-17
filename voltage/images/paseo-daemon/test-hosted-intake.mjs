// Exercise discovery and direct calls against the real stdio server with no network.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";

const require = createRequire("/usr/local/lib/node_modules/@getpaseo/server/package.json");
const { Client } = await import(pathToFileURL(require.resolve("@modelcontextprotocol/sdk/client/index.js")));
const { StdioClientTransport } = await import(pathToFileURL(require.resolve("@modelcontextprotocol/sdk/client/stdio.js")));
const channel = "11111111-1111-4111-8111-111111111111";
const root = "b".repeat(64);
const env = {
  BUZZ_LIFIC_HOSTED: "1", BUZZ_PASEO_OWNER: "a".repeat(64), BUZZ_LIFIC_CHANNEL: channel,
  BUZZ_LIFIC_URL: "https://lific.buzz-lific.svc.cluster.local", BUZZ_LIFIC_PROJECT_ID: "7",
  BUZZ_LIFIC_CONTROLLER_OWNER: "operator", BUZZ_LIFIC_KEY_FILE: "/var/run/ghost-kitchen-lific/key",
  BUZZ_LIFIC_REPOSITORY: "voltagecloud/ghost-kitchen", BUZZ_LIFIC_BRANCH: "main",
  ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_API_TOKEN: "s".repeat(32),
};
const client = new Client({ name: "hosted-intake-test", version: "1" });
const transport = new StdioClientTransport({ command: process.execPath,
  args: ["/usr/local/lib/paseo-buzz/tools.mjs"], env });
try {
  await client.connect(transport);
  const { tools } = await client.listTools();
  const dedicated = process.geteuid() === 65532;
  assert.deepEqual(tools.map(tool => tool.name), dedicated
    ? ["lific_intake", "lific_queue_preview", "lific_return"] : []);
  if (dedicated) assert.deepEqual(tools[0].inputSchema.properties.action.enum, ["draft"]);
  for (const name of ["buzz_write", "order_up_write", "lific_intake"]) {
    const result = await client.callTool({ name, arguments: { action: "create-issue", channel, root } });
    assert.equal(result.isError, true);
    assert.match(result.content[0].text, /Hosted action unavailable/);
  }
} finally {
  await client.close();
}
