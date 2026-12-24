import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

// Install Paseo and the matching @getpaseo/client under PASEO_TEST_PREFIX.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const { build } = createRequire(join(prefix, "package.json"))("esbuild");
const root = await mkdtemp(join(tmpdir(), "buzz-credential-status-test-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "contracts.mjs");
await build({
  entryPoints: [fileURLToPath(new URL("./shared/contracts.ts", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "esm",
  nodePaths: [join(prefix, "node_modules")], logLevel: "error",
});
const { accountProfile, storedCredentialStatus } = await import(pathToFileURL(output).href);

// The CLI's `paseo profile` output for a manager summary, parsed by the plugin's schema.
const profile = (patch) => accountProfile.parse({
  stored: true, github_login: null, git_name: null, git_email: null, github_token: null,
  git_signing_key: null, via_profile: null, op_token: null, codex_login: null, models: null, ...patch,
});

test("stored credential labels distinguish configured, absent and unavailable", () => {
  const cases = [
    // A failed or missing manager read is unknown for both labels.
    [null, "git_signing_key", "unavailable"],
    [null, "codex_login", "unavailable"],
    // The manager confirmed that no profile is stored.
    [profile({ stored: false }), "git_signing_key", "absent"],
    [profile({ stored: false }), "codex_login", "absent"],
    // A stored profile with each credential.
    [profile({ git_signing_key: true }), "git_signing_key", "configured"],
    [profile({ codex_login: true }), "codex_login", "configured"],
    // A stored profile without the signing key reports false.
    [profile({ git_signing_key: false }), "git_signing_key", "absent"],
    // The manager omits codex_login without a login, and the CLI maps that to null.
    [profile({ codex_login: null }), "codex_login", "absent"],
    [profile({ codex_login: false }), "codex_login", "absent"],
    // A stored profile from a manager that predates the signing-key field.
    [profile({ git_signing_key: null }), "git_signing_key", "unavailable"],
  ];
  for (const [input, key, expected] of cases) {
    assert.equal(storedCredentialStatus(input, key), expected, `${key} for ${JSON.stringify(input)}`);
  }
});

test("each label reads only its own credential", () => {
  assert.equal(storedCredentialStatus(profile({ git_signing_key: true, codex_login: null }), "codex_login"), "absent");
  assert.equal(storedCredentialStatus(profile({ git_signing_key: null, codex_login: true }), "git_signing_key"), "unavailable");
});

test("owner status accepts names only and drops credential values", () => {
  const status = profile({ github_owners: ["example-org"], paseo_github_owners: ["example-user"], tokens: { "example-user": "fixture" } });
  assert.deepEqual(status.github_owners, ["example-org"]);
  assert.deepEqual(status.paseo_github_owners, ["example-user"]);
  assert.ok(!("tokens" in status));
  assert.throws(() => profile({ github_owners: ["github_pat_fixture"] }));
});
