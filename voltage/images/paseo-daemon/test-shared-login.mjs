import { randomUUID } from "node:crypto";
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { checkedTokens, launch, parseGrant } from "./shared-login.mjs";
import { spawnSync } from "node:child_process";
import { reconcileWorkAccounts } from "./managed-config.mjs";
import { EXIT_CONFIG, EXIT_REVOKED } from "./work-account-launch.mjs";

const dir = await mkdtemp(path.join(tmpdir(), "shared-test-"));
const env = { HOME: dir, PASEO_CREDENTIALS_DIR: dir, CODEX_ACCESS_TOKEN: "at-old", OPENAI_API_KEY: "unused" };
const root = path.join(dir, "runtime");
const grant = { url: "https://broker.invalid/oauth/token", ca_certificate: "-----BEGIN CERTIFICATE-----\nfixture",
  refresh_token: "fixture." + "a".repeat(32) + ".seed" };
const claims = { "https://api.openai.com/auth": { chatgpt_account_id: "fixture" } };
const reply = { access_token: "synthetic", account_id: "fixture",
  id_token: "e30." + Buffer.from(JSON.stringify(claims)).toString("base64url") + ".fake",
  refresh_token: grant.refresh_token.replace("seed", randomUUID()) };
const logs = [];
const python = existsSync("/usr/bin/python3") ? "/usr/bin/python3" : spawnSync("sh", ["-c", "command -v python3"], { encoding: "utf8" }).stdout.trim();
const options = { env, credentialsFile: path.join(dir, "codex-login.json"), binary: process.execPath, root, exchange: async () => reply, pollMs: 20,
  graceMs: 100, log: (line) => logs.push(line), python };
const file = path.join(dir, "codex-login.json");
const save = (value) => writeFile(file, JSON.stringify(value));
try {
  const disabled = { agents: { providers: { codex: { enabled: false } } } };
  assert.deepEqual(await reconcileWorkAccounts(disabled, options), disabled);
  await save(grant);
  assert.deepEqual(await reconcileWorkAccounts(disabled, { env }), disabled);
  const enabled = await reconcileWorkAccounts(disabled, options);
  assert.equal(enabled.agents.providers.codex.enabled, true);
  assert.equal(enabled.agents.providers.codex.env.CODEX_ACCESS_TOKEN, "");
  assert.ok(!JSON.stringify(enabled).includes(grant.refresh_token));
  assert.deepEqual(await reconcileWorkAccounts(enabled, options), enabled);
  const probe = `
    const fs = require("node:fs"), assert = require("node:assert/strict"), e = process.env;
    assert.ok(!e.CODEX_ACCESS_TOKEN && !e.OPENAI_API_KEY);
    assert.equal(e.CODEX_REFRESH_TOKEN_URL_OVERRIDE, "https://broker.invalid/oauth/token");
    assert.ok(fs.existsSync(e.CODEX_CA_CERTIFICATE));
    const file = e.CODEX_HOME + "/auth.json";
    assert.equal(fs.statSync(file).mode & 0o777, 0o600);
    assert.equal(JSON.parse(fs.readFileSync(file)).tokens.account_id, "fixture");
    assert.ok(fs.statSync(e.CODEX_HOME + "/sessions").isDirectory());
  `;
  const run = () => launch(["-e", probe], options);
  assert.deepEqual(await Promise.all([run(), run()]), [{ code: 0 }, { code: 0 }]);
  assert.deepEqual(await readdir(root), []);
  // A changed picker choice survives, but auth and provider overrides do not.
  const change = 'model = "fixture-model"\nmodel_reasoning_effort = "high"\n';
  const update = change + 'openai_base_url = "https://unused.invalid"\n[profile]\nmodel = "ignored"\n';
  const modify = 'require("node:fs").writeFileSync(process.env.CODEX_HOME + "/config.toml", ' + JSON.stringify(update) + ')';
  assert.equal((await launch(["-e", modify], options)).code, 0);
  const verify = 'require("node:assert/strict").equal(require("node:fs").readFileSync(process.env.CODEX_HOME + "/config.toml", "utf8"), ' +
    JSON.stringify(change + 'cli_auth_credentials_store = "file"\n') + ')';
  assert.equal((await launch(["-e", verify], options)).code, 0);
  assert.deepEqual(await readdir(root), []);
  // Cancel the launcher after it has written its cache, before native startup.
  const cancellation = spawnSync(process.execPath, ["--input-type=module", "-e", `
    import { launch } from "${new URL("./shared-login.mjs", import.meta.url)}";
    import fs from "node:fs/promises";
    import { syncBuiltinESMExports } from "node:module";
    const write = fs.writeFile;
    fs.writeFile = async (name, ...args) => {
      await write(name, ...args);
      if (name.endsWith("/auth.json")) {
        process.kill(process.pid, "SIGTERM");
        await new Promise(resolve => setTimeout(resolve, 50));
      }
    };
    syncBuiltinESMExports();
    const result = await launch(["-e", "process.exit(42)"], {
      ...JSON.parse(process.argv[1]), exchange: async () => JSON.parse(process.argv[2]),
      log: () => {},
    });
    process.exitCode = result.code;
  `, JSON.stringify(options), JSON.stringify(reply)], { timeout: 5000 });
  assert.equal(cancellation.status, EXIT_CONFIG);
  assert.deepEqual(await readdir(root), []);
  // Signal the launcher only once the child is running and ignoring termination.
  const running = spawnSync(process.execPath, ["--input-type=module", "-e", `
    import { launch } from "${new URL("./shared-login.mjs", import.meta.url)}";
    const child = "process.on('SIGTERM', () => {}); process.kill(process.ppid, 'SIGTERM'); setTimeout(() => process.exit(42), 3000)";
    const result = await launch(["-e", child], {
      ...JSON.parse(process.argv[1]), exchange: async () => JSON.parse(process.argv[2]),
      log: () => {},
    });
    process.exitCode = result.signal === "SIGKILL" ? 0 : 1;
  `, JSON.stringify(options), JSON.stringify(reply)], { timeout: 5000 });
  assert.equal(running.status, 0);
  assert.deepEqual(await readdir(root), []);
  for (const bad of [{ account_id: "wrong" }, { refresh_token: "mismatch" }, { refresh_token: grant.refresh_token }, { access_token: "" }]) {
    assert.equal((await launch([], { ...options, exchange: async () => ({ ...reply, ...bad }) })).code, EXIT_CONFIG);
  }
  // A late bootstrap response cannot start a process under a replaced grant.
  const replaced = { ...grant, refresh_token: grant.refresh_token.replace("a".repeat(32), "c".repeat(32)) };
  assert.equal((await launch([], { ...options, exchange: async () => { await save(replaced); return reply; } })).code, EXIT_CONFIG);
  await save(grant);
  const revoke = probe + `fs.unlinkSync(process.env.PASEO_CREDENTIALS_DIR + "/codex-login.json");setInterval(()=>{},1000);`;
  assert.equal((await launch(["-e", revoke], options)).code, EXIT_REVOKED);
  assert.deepEqual(await readdir(root), []);
  assert.deepEqual(await reconcileWorkAccounts(enabled, options), disabled);
  assert.equal((await run()).code, EXIT_CONFIG);
  for (const value of [null, "synthetic-secret", { ...grant, url: "http://broker.invalid/oauth/token" }]) {
    await save(value);
    assert.equal((await run()).code, EXIT_CONFIG);
  }
  for (const secret of [grant.refresh_token, reply.refresh_token, "synthetic-secret"]) {
    assert.ok(!logs.join("").includes(secret));
  }
  // Work-account refresh grants (`wa_<26>.<32hex>.seed`) validate cleanly through parseGrant & checkedTokens.
  const waId = "wa_" + "a".repeat(26);
  const waGrant = { ...grant, refresh_token: `${waId}.${"b".repeat(32)}.seed` };
  assert.deepEqual(parseGrant(JSON.stringify(waGrant), { accountId: waId }), waGrant);
  const waReply = { ...reply, refresh_token: waGrant.refresh_token.replace("seed", randomUUID()) };
  assert.equal(checkedTokens(waGrant, waReply).refresh_token, waReply.refresh_token);
  assert.throws(() => parseGrant(JSON.stringify(waGrant), { accountId: "wa_" + "c".repeat(26) }));
} finally {
  await rm(dir, { recursive: true, force: true });
}
