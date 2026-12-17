// Codex model discovery through the hosted daemon's Paseo provider, with a
// synthetic ChatGPT account and a loopback model service. No network or real
// credentials are used.
//
//   node test-codex-models.mjs <@getpaseo/server dir> [codex] [previous codex]
//
// Without a Codex path, Paseo finds Codex as the daemon does.
// The picker must list exactly the models the provider advertises for the
// account: a new provider model appears without a catalog edit, and a model
// in Codex's bundled catalog that the provider does not advertise stays out.
// Codex sends its version with each catalog request, and the provider omits
// models whose minimal_client_version is newer. With a previous Codex binary,
// the test upgrades one home in place and checks that the saved model and
// reasoning effort survive and that the new Codex asks the provider again
// instead of reusing the catalog the old one cached.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

// Paseo starts Codex with its own environment plus the provider's. Keep any
// real account credential of the test host out of the fixture.
for (const name of ["CODEX_ACCESS_TOKEN", "OPENAI_API_KEY", "CODEX_API_KEY"]) delete process.env[name];
const [serverDir, codex, previousCodex] = process.argv.slice(2);
if (!serverDir) throw new Error("usage: test-codex-models.mjs <@getpaseo/server dir> [codex] [previous codex]");
const { CodexAppServerAgentClient } = await import(pathToFileURL(
  join(serverDir, "dist/server/server/agent/providers/codex-app-server-agent.js")).href);

// The ID of the newest Astra model and the first Codex release that may use it,
// from minimal_client_version in Codex's bundled catalog (rust-v0.177.4).
const ASTRA = "gpt-6.3-astra";
const ASTRA_MIN_CODEX = [0, 177, 0];
// A model that no Codex release ships in its bundled catalog.
const NEW_MODEL = "gpt-fixture-provider-only";
// A bundled model the fixture account's plan does not include.
const UNAVAILABLE = "gpt-6.2-astra";

const model = (slug, priority, minimal = "0.150.0") => ({
  slug, display_name: slug, description: `Fixture ${slug}`, priority,
  default_reasoning_level: "low",
  supported_reasoning_levels: ["low", "medium", "high"].map(effort => ({ effort, description: effort })),
  shell_type: "shell_command", visibility: "list", supported_in_api: true,
  minimal_client_version: minimal, upgrade: null, availability_nux: null,
  base_instructions: "Fixture instructions.", supports_reasoning_summaries: true,
  support_verbosity: false, default_verbosity: null, apply_patch_tool_type: "freeform",
  truncation_policy: { mode: "tokens", limit: 10000 }, supports_parallel_tool_calls: true,
  context_window: 272000, experimental_supported_tools: [], input_modalities: ["text"],
});
// What the provider offers this account, before the client-version gate.
const entitled = [
  model(ASTRA, 1, ASTRA_MIN_CODEX.join(".")),
  model("gpt-6.2-sol", 2),
  model(NEW_MODEL, 3),
];
const older = (version, minimal) => {
  const [a, b] = [version, minimal].map(value => value.split(".").map(Number));
  for (let index = 0; index < 3; index += 1) {
    if (a[index] !== b[index]) return a[index] < b[index];
  }
  return false;
};
const requests = [];
const unexpected = [];
const service = createServer((request, response) => {
  const url = new URL(request.url, "http://fixture");
  if (request.method !== "GET" || url.pathname !== "/backend-api/codex/models") {
    unexpected.push(`${request.method} ${url.pathname}`);
    response.writeHead(404).end();
    return;
  }
  const clientVersion = url.searchParams.get("client_version") ?? "";
  requests.push({ clientVersion, authorization: request.headers.authorization ?? "" });
  const models = entitled.filter(entry => /^\d+\.\d+\.\d+$/.test(clientVersion) &&
    !older(clientVersion, entry.minimal_client_version));
  response.writeHead(200, { "content-type": "application/json", etag: `"${clientVersion}"` });
  response.end(JSON.stringify({ models }));
});
await new Promise(resolve => service.listen(0, "127.0.0.1", resolve));
const { port } = service.address();

// The hosted daemon passes its account as CODEX_ACCESS_TOKEN, which Codex
// resolves online to a ChatGPT account. A stored ChatGPT sign-in takes the same
// account catalog path without that lookup.
const encode = value => Buffer.from(JSON.stringify(value)).toString("base64url");
const idToken = [encode({ alg: "none", typ: "JWT" }), encode({
  email: "fixture@example.invalid",
  "https://api.openai.com/auth": { chatgpt_plan_type: "plus", chatgpt_account_id: "acct-fixture" },
}), encode("signature")].join(".");
const accessToken = "synthetic-chatgpt-access-token";
const home = mkdtempSync(join(tmpdir(), "codex-models-"));
const codexHome = join(home, ".codex");
execFileSync("mkdir", ["-m", "0700", codexHome]);
writeFileSync(join(codexHome, "auth.json"), JSON.stringify({
  auth_mode: "chatgpt", OPENAI_API_KEY: null, last_refresh: new Date().toISOString(),
  tokens: { id_token: idToken, access_token: accessToken, refresh_token: "synthetic-refresh", account_id: "acct-fixture" },
}), { mode: 0o600 });
// A saved selection, as Codex writes it when a developer picks a model.
writeFileSync(join(codexHome, "config.toml"),
  `# """\ndeveloper_instructions = """Fixture\nline two"""\nmodel = 'gpt-6.2-sol'\nmodel_reasoning_effort = 'high'\nopenai_base_url = "http://127.0.0.1:${port}/backend-api/codex"\n`);

const logger = { child() { return logger; }, trace() {}, debug() {}, info() {}, warn() {}, error() {}, fatal() {} };
async function catalog(binary, command) {
  const env = { HOME: home, CODEX_HOME: codexHome };
  const version = execFileSync(binary ?? "codex", ["--version"], { encoding: "utf8", env: { ...process.env, ...env } })
    .trim().replace(/^codex-cli /, "");
  const client = new CodexAppServerAgentClient(logger,
    command || binary ? { env, command: { mode: "replace", argv: command ?? [binary] } } : { env });
  const seen = requests.length;
  const { models } = await client.fetchCatalog({ cwd: home });
  const sent = requests.slice(seen);
  assert.ok(sent.length > 0, `Codex ${version} did not ask the provider for its models (other requests: ${unexpected.join(", ") || "none"})`);
  for (const request of sent) {
    assert.equal(request.clientVersion, version, `Codex ${version} identified itself as ${request.clientVersion}`);
    // Compare without printing header values.
    assert.ok(request.authorization === `Bearer ${accessToken}`, "the catalog request uses the account");
  }
  return { version, models };
}

try {
  if (previousCodex) {
    const before = await catalog(previousCodex);
    assert.ok(older(before.version, ASTRA_MIN_CODEX.join(".")), "previous Codex predates the Astra gate");
    assert.ok(!before.models.some(entry => entry.id === ASTRA), `Codex ${before.version} must not receive ${ASTRA}`);
  }
  const { version, models } = await catalog(codex);
  if (process.env.SHARED_LAUNCHER) {
    const grant = join(home, "grant.json");
    const wrapper = join(home, "fixture.mjs");
    const prefix = "fixture." + "a".repeat(32) + ".";
    writeFileSync(grant, JSON.stringify({ url: "https://broker.invalid/oauth/token",
      ca_certificate: "-----BEGIN CERTIFICATE-----\nfixture", refresh_token: prefix + "seed" }));
    const reply = { id_token: idToken, account_id: "acct-fixture", access_token: accessToken,
      refresh_token: prefix + "12345678-1234-4234-8234-123456789abc" };
    const endpoint = 'openai_base_url="http://127.0.0.1:' + port + '/backend-api/codex"';
    writeFileSync(wrapper, [
      'import { launch } from ' + JSON.stringify(pathToFileURL(process.env.SHARED_LAUNCHER).href) + ';',
      'const result = await launch(["-c", ' + JSON.stringify(endpoint) + ', ...process.argv.slice(2)], {',
      '  binary: ' + JSON.stringify(codex ?? "/usr/local/bin/codex") + ',',
      '  root: ' + JSON.stringify(join(home, "runtime")) + ', credentialsFile: ' + JSON.stringify(grant) + ',',
      '  exchange: async () => (' + JSON.stringify(reply) + ') });',
      'process.exitCode = result.code ?? 1;',
    ].join("\n"));
    for (let attempt = 0; attempt < 2; attempt++) {
      const shared = await catalog(codex, [process.execPath, wrapper]);
      const selected = shared.models.find(entry => entry.isDefault);
      assert.equal(selected?.id, "gpt-6.2-sol");
      assert.equal(selected.defaultThinkingOptionId, "high");
    }
  }
  const ids = models.map(entry => entry.id);
  assert.ok(!older(version, ASTRA_MIN_CODEX.join(".")),
    `Codex ${version} is older than ${ASTRA_MIN_CODEX.join(".")}, so the provider withholds ${ASTRA}`);
  assert.deepEqual(ids, [ASTRA, "gpt-6.2-sol", NEW_MODEL], "the picker lists exactly the advertised models");
  assert.ok(!ids.includes(UNAVAILABLE), "a bundled model the provider does not advertise is not offered");
  const saved = models.find(entry => entry.id === "gpt-6.2-sol");
  assert.equal(saved.isDefault, true, "the saved model stays selected");
  assert.equal(saved.defaultThinkingOptionId, "high", "the saved reasoning effort stays selected");
  assert.equal(models.filter(entry => entry.isDefault).length, 1);
  console.log(`PASS: Codex ${version} lists the provider's models for the account${previousCodex ? " after an in-place upgrade" : ""}`);
} finally {
  service.close();
  rmSync(home, { recursive: true, force: true });
}
