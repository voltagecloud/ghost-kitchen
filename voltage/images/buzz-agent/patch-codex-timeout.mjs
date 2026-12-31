// codex-acp constructs mcp_servers from session/new. A static config.toml
// entry with this name would suppress the harness's per-session command and env.
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

const path = process.argv[2] ?? "node_modules/@agentclientprotocol/codex-acp/dist/index.js";
const source = readFileSync(path, "utf8");
const marker = '      "command": mcpServer.command,';
assert.equal(source.split(marker).length, 2, "Review codex-acp stdio server config after upgrade");
const patched = source.replace(marker, marker + '\n      ...(mcpServer.name === "buzz-dev-mcp" ? { tool_timeout_sec: 1260 } : {}),');

// Exercise the installed adapter's conversion without starting Codex.
const start = patched.indexOf("  createMcpSeverConfig(mcpServer) {");
const end = patched.indexOf("\n  }", start);
assert.ok(start >= 0 && end > start, "Review codex-acp server conversion");
const adapter = new Function("return ({" + patched.slice(start, end + 4) + "})")();
const server = { command: "buzz-dev-mcp", args: [], env: [{ name: "BUZZ_ACP_MCP_ENV_FILE", value: "/fixture" }] };
const expected = { ...server, env: { BUZZ_ACP_MCP_ENV_FILE: "/fixture" } };
assert.deepEqual(adapter.createMcpSeverConfig({ ...server, name: "buzz-dev-mcp" }),
  { ...expected, tool_timeout_sec: 1260 });
assert.deepEqual(adapter.createMcpSeverConfig({ ...server, name: "other" }), expected);
writeFileSync(path, patched);
