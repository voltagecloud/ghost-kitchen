import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";

// Registration excerpt from @getpaseo/server 0.18.2. Exercise the build script,
// including its refusal to patch a missing or ambiguous upstream target.
const registration = `        server.registerTool(tool.name, {
            title: tool.title,
            description: tool.description,
            // Paseo declares tool schemas through the \`zod\` root entry; the SDK types
            // its input schema through the \`zod/v4\` core entry. Both are the same zod
            // runtime, but the two entry points carry distinct type identities, so a
            // single narrowing cast is required at this boundary.
            inputSchema: tool.inputSchema,
        }, handler);`;
const directory = mkdtempSync(path.join(tmpdir(), "paseo-annotation-"));
try {
  const target = path.join(directory, "mcp-server.js");
  const patch = (source) => {
    writeFileSync(target, source);
    return spawnSync(process.execPath, [fileURLToPath(new URL("./annotate-activity.mjs", import.meta.url)), target], { encoding: "utf8" });
  };
  assert.equal(patch(registration).status, 0);
  const result = readFileSync(target, "utf8");
  const annotation = 'tool.name === "get_agent_activity" ? { annotations: { readOnlyHint: true } } : {}';
  assert.equal(result.split(annotation).length - 1, 1);
  assert.ok(result.includes("// Paseo declares tool schemas"));
  assert.ok(result.includes("inputSchema: tool.inputSchema,"));
  for (const source of ["upstream target moved", registration + "\n" + registration]) {
    const failure = patch(source);
    assert.notEqual(failure.status, 0);
    assert.match(failure.stderr, /Review the Paseo activity annotation/);
    assert.equal(readFileSync(target, "utf8"), source);
  }
} finally {
  rmSync(directory, { recursive: true, force: true });
}
console.log("test-annotate-activity: ok");
