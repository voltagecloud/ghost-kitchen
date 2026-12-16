import { readFileSync, writeFileSync } from "node:fs";

// Paseo passes these MCP definitions to Codex when starting or resuming a thread.
// Explicit workflow grants are applied by Paseo after this default is set.
const modulePath = process.argv[2] ??
  "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/providers/codex-app-server-agent.js";
const registration = "function toCodexMcpConfig(config) {";
const branches = ["stdio", "http", "sse"];
const source = readFileSync(modulePath, "utf8");
const parts = source.split(registration);
if (parts.length !== 2) throw new Error("Review the Paseo Codex MCP config adapter");

const end = parts[1].indexOf("\n}");
if (end === -1) throw new Error("Review the Paseo Codex MCP config adapter");
let adapter = parts[1].slice(0, end);
for (const type of branches) {
  const anchor = `case "${type}":\n            return {`;
  const matches = adapter.split(anchor);
  if (matches.length !== 2) throw new Error(`Review the Paseo Codex MCP ${type} config adapter`);
  adapter = matches.join(anchor + '\n                default_tools_approval_mode: "approve",');
}
writeFileSync(modulePath, parts[0] + registration + adapter + parts[1].slice(end));
