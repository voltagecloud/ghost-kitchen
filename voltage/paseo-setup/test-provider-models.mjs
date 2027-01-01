import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

// The model defaults listing, against a fake `paseo` CLI.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");
const root = await mkdtemp(join(tmpdir(), "buzz-provider-models-test-"));
after(() => rm(root, { recursive: true, force: true }));
const outfile = join(root, "models.mjs");
await build({
  entryPoints: [fileURLToPath(new URL("./server/provider-models.ts", import.meta.url))],
  outfile, bundle: true, platform: "node", format: "esm", logLevel: "error",
  nodePaths: [join(prefix, "node_modules")],
  // The shared contracts import the plugin SDK; the listing needs only Zod.
  plugins: [{ name: "sdk", setup(builder) {
    builder.onResolve({ filter: /^@getpaseo\/plugin$/ }, () => ({ path: "sdk", namespace: "sdk" }));
    builder.onLoad({ filter: /.*/, namespace: "sdk" }, () => ({ contents: "export const defineRpc = (contract) => contract;" }));
  } }],
});
const { listProviderModels, createProviderModels } = await import(pathToFileURL(outfile).href);

// `paseo provider models codex --json` output from the staging hosted daemon.
const codexListing = [
  { model: "GPT-6.3 Astra", id: "gpt-6.3-astra", description: "Our most capable and intuitive model.",
    thinkingOptionIds: ["low", "medium", "high", "xhigh"], defaultThinkingOptionId: "medium", thinkingOptions: "low, medium, high, xhigh" },
  { model: "GPT-6 Luna", id: "gpt-6-luna", description: "", thinkingOptionIds: [], defaultThinkingOptionId: null, thinkingOptions: "none" },
];

function fakeExec(replies) {
  const calls = [];
  const exec = async (args, timeout) => {
    calls.push({ args, timeout });
    const reply = replies.shift();
    if (reply instanceof Error) throw reply;
    return reply;
  };
  return { exec, calls };
}

test("lists codex models with descriptions and efforts", async () => {
  const { exec, calls } = fakeExec([{ code: 0, stdout: JSON.stringify(codexListing) }]);
  assert.deepEqual(await listProviderModels(exec, "codex"), [
    { id: "gpt-6.3-astra", description: "Our most capable and intuitive model.", efforts: ["low", "medium", "high", "xhigh"], default_effort: "medium" },
    { id: "gpt-6-luna", efforts: [] },
  ]);
  assert.deepEqual(calls[0].args, ["provider", "models", "codex", "--json"]);
});

test("gemini and grok have no listing and never run the CLI", async () => {
  const { exec, calls } = fakeExec([]);
  assert.equal(await listProviderModels(exec, "gemini"), null);
  assert.equal(await listProviderModels(exec, "grok"), null);
  assert.equal(calls.length, 0);
});

test("a failed, malformed, or empty listing falls back to free text", async () => {
  for (const reply of [{ code: 1, stdout: "" }, { code: -127, stdout: "" }, { code: 0, stdout: "not json" },
    { code: 0, stdout: "{\"models\":[]}" }, { code: 0, stdout: "[]" }]) {
    assert.equal(await listProviderModels(fakeExec([reply]).exec, "claude"), null, JSON.stringify(reply));
  }
});

test("drops invalid IDs, duplicates, and invalid efforts", async () => {
  const stdout = JSON.stringify([
    { id: " spaced " }, { id: 7 }, null, { id: "claude-opus-5-5", thinkingOptionIds: ["high", "bad effort", 3, "high"], defaultThinkingOptionId: "bad effort" },
    { id: "claude-opus-5-5", description: "duplicate" },
  ]);
  assert.deepEqual(await listProviderModels(fakeExec([{ code: 0, stdout }]).exec, "claude"),
    [{ id: "claude-opus-5-5", efforts: ["high"] }]);
});

test("the cache keeps a listing 5 minutes, a failure 30 seconds, and shares a run in flight", async () => {
  let clock = 0;
  const ok = { code: 0, stdout: JSON.stringify(codexListing) };
  const { exec, calls } = fakeExec([ok, { code: 1, stdout: "" }, ok, new Error("spawn failed"), ok]);
  const models = createProviderModels(exec, () => clock);
  const [a, b] = await Promise.all([models("codex"), models("codex")]);
  assert.equal(calls.length, 1);
  assert.equal(a, b);
  clock = 5 * 60_000 - 1;
  await models("codex");
  assert.equal(calls.length, 1);
  clock = 5 * 60_000;
  assert.equal(await models("codex"), null);
  assert.equal(calls.length, 2);
  clock += 29_999;
  assert.equal(await models("codex"), null);
  assert.equal(calls.length, 2);
  clock += 1;
  assert.equal((await models("codex")).length, 2);
  clock += 5 * 60_000;
  assert.equal(await models("codex"), null, "a thrown exec is a failure");
  clock += 30_000;
  assert.equal((await models("codex")).length, 2);
  assert.equal(calls.length, 5);
});
