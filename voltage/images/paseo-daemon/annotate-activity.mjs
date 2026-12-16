import { readFileSync, writeFileSync } from "node:fs";

const modulePath = process.argv[2] ?? "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/mcp-server.js";
const registration = [
  "        server.registerTool(tool.name, {",
  "            title: tool.title,",
  "            description: tool.description,",
].join("\n");
const parts = readFileSync(modulePath, "utf8").split(registration);
if (parts.length !== 2) {
  throw new Error("Review the Paseo activity annotation for the new MCP tool registration");
}
const annotation = '            ...(tool.name === "get_agent_activity" ? { annotations: { readOnlyHint: true } } : {}),';
writeFileSync(modulePath, parts.join(registration + "\n" + annotation));
