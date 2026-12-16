import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { once } from "node:events";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, test } from "node:test";

// The hosted daemon's Sandbox manager key: its own variable wins over the
// relay's NIP-11, and the manager agent's BUZZ_MANAGER_PUBKEY is never read.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const root = await mkdtemp(join(tmpdir(), "buzz-hosted-manager-test-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "buzz.cjs");
await build({ entryPoints: [fileURLToPath(new URL("./server/buzz.ts", import.meta.url))], outfile: output,
  bundle: true, platform: "node", format: "cjs", nodePaths: [join(prefix, "node_modules")], logLevel: "error" });

const relayKey = "e".repeat(64);
const relay = createServer((request, response) => {
  response.setHeader("Content-Type", "application/nostr+json");
  response.end(JSON.stringify({ sandbox_manager: relayKey }));
}).listen(0, "127.0.0.1");
await once(relay, "listening");
after(() => relay.close());

test("BUZZ_SANDBOX_MANAGER_PUBKEY wins; BUZZ_MANAGER_PUBKEY is never the Sandbox manager", async () => {
  process.env.BUZZ_RELAY_URL = `ws://127.0.0.1:${relay.address().port}`;
  process.env.BUZZ_MANAGER_PUBKEY = "f".repeat(64);
  const { hostedManager } = load(output);
  const signal = new AbortController().signal;
  process.env.BUZZ_SANDBOX_MANAGER_PUBKEY = "d".repeat(64);
  assert.equal(await hostedManager(signal), "d".repeat(64));
  delete process.env.BUZZ_SANDBOX_MANAGER_PUBKEY;
  assert.equal(await hostedManager(signal), relayKey, "falls back to NIP-11, not the manager agent");
});
