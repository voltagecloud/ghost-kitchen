// Hosted work accounts: file validation, provider generation and the account
// launcher with fake native CLIs. All tokens are synthetic.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { spawnSync } from "node:child_process";
import { EventEmitter } from "node:events";
import { chmod, mkdtemp, readdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  LAUNCHER, MAX_WORK_ACCOUNTS_BYTES, NODE, displayAlias, launchedAccount, parseWorkAccounts, readWorkAccounts,
  workAccountLabel, workAccountsFile,
} from "./usage/server/work-accounts.mjs";
import { DISABLED_PASEO_TOOLS, assistantPolicy, assistantProvider, withWorkAccounts, workAccountProviders } from "./assistant-providers.mjs";
import { EXIT_CONFIG, EXIT_REVOKED, EXIT_USAGE, runWorkAccount } from "./work-account-launch.mjs";

const directory = path.dirname(fileURLToPath(import.meta.url));
const id = (letter) => `wa_${letter.repeat(26)}`;
const claude = { id: id("a"), provider: "claude", alias: "Acme Claude", token: "sk-ant-oat01-synthetic-claude" };
const codex = { id: id("b"), provider: "codex", alias: "Acme GPT", token: "at-synthetic-codex" };
const codexGrant = {
  id: id("d"),
  provider: "codex",
  alias: "Acme ChatGPT Broker",
  grant: {
    url: "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token",
    ca_certificate: "-----BEGIN CERTIFICATE-----\nsynthetic-ca\n-----END CERTIFICATE-----\n",
    refresh_token: `${id("d")}.${"f".repeat(32)}.seed`,
  },
};
const geminiLoginPayload = (email = "alice@voltage.cloud", overrides = {}) => Buffer.from(JSON.stringify({
  auth_method: "consumer",
  id_token_email: email,
  token: { access_token: "synthetic-gemini-access", refresh_token: "synthetic-gemini-refresh" },
  ...overrides,
})).toString("base64");
const gemini = { id: id("e"), provider: "gemini", alias: "Acme Gemini", login: geminiLoginPayload() };
const grokLoginPayload = (overrides = {}) => Buffer.from(JSON.stringify({
  "https://auth.x.ai::user-1": { key: "synthetic-grok-access", refresh_token: "synthetic-grok-refresh", email: "alice@voltage.cloud" },
  ...overrides,
})).toString("base64");
const grok = { id: id("f"), provider: "grok", alias: "Acme Grok", login: grokLoginPayload() };
const file = (accounts, version = 1) => JSON.stringify({ version, accounts });

// Parsing: strict shape (v1 and v2), bounded size, and no value in any error.
assert.deepEqual(parseWorkAccounts(file([codex, claude])), [codex, claude], "file order is kept");
assert.deepEqual(parseWorkAccounts(file([])), []);
assert.deepEqual(parseWorkAccounts(file([claude, codexGrant, codex, gemini, grok], 2)), [claude, codexGrant, codex, gemini, grok], "v2 supports all 4 providers");
for (const [row, text, message] of [
  ["not JSON", `{"version":1,"accounts":[{"token":"${claude.token}"`, /not valid JSON/],
  ["unknown version", file([claude], 3), /unsupported version/],
  ["extra top-level key", JSON.stringify({ version: 1, accounts: [], extra: 1 }), /only version and accounts/],
  ["accounts not an array", JSON.stringify({ version: 1, accounts: {} }), /array of at most 32/],
  ["too many accounts", file(Array.from({ length: 33 }, () => codex)), /at most 32/],
  ["gemini in v1", file([{ ...claude, provider: "gemini" }], 1), /provider is not supported/],
  ["unknown provider v2", file([{ ...claude, provider: "unknown" }], 2), /provider is not supported/],
  ["bad id", file([{ ...claude, id: "wa_UPPER" }]), /id is invalid/],
  ["duplicate id", file([claude, { ...codex, id: claude.id }]), /id is duplicated/],
  ["extra account key", file([{ ...claude, extra: true }]), /only id, provider, alias and token/],
  ["empty alias", file([{ ...claude, alias: "" }]), /alias must have 1 to 48/],
  ["long alias", file([{ ...claude, alias: "x".repeat(49) }]), /alias must have 1 to 48/],
  ["wrong token kind", file([{ ...claude, token: codex.token }]), /not a valid Claude token/],
  ["codex token prefix", file([{ ...codex, token: "sk-ant-oat01-x" }]), /not a valid ChatGPT token/],
  ["token whitespace", file([{ ...codex, token: "at-a b" }]), /token is not valid|not a valid ChatGPT token/],
  ["bare prefix", file([{ ...codex, token: "at-" }]), /not a valid ChatGPT token/],
  ["v2 codex mixed grant and token", file([{ ...codexGrant, token: codex.token }], 2), /only id, provider, alias and grant/],
  ["v2 codex grant wrong account id", file([{ ...codexGrant, grant: { ...codexGrant.grant, refresh_token: `${id("b")}.${"f".repeat(32)}.seed` } }], 2), /not a valid ChatGPT broker grant/],
  ["v2 codex grant http url", file([{ ...codexGrant, grant: { ...codexGrant.grant, url: "http://broker.invalid/oauth/token" } }], 2), /not a valid ChatGPT broker grant/],
  ["v2 codex grant wrong path", file([{ ...codexGrant, grant: { ...codexGrant.grant, url: "https://broker.invalid/other" } }], 2), /not a valid ChatGPT broker grant/],
  ["v2 codex grant bad cert", file([{ ...codexGrant, grant: { ...codexGrant.grant, ca_certificate: "not-a-cert" } }], 2), /not a valid ChatGPT broker grant/],
  ["v2 gemini bad base64", file([{ ...gemini, login: "not-base64!!!" }], 2), /not a valid Gemini sign-in/],
  ["v2 gemini non-voltage email", file([{ ...gemini, login: geminiLoginPayload("alice@gmail.com") }], 2), /not a valid Gemini sign-in/],
  ["v2 gemini non-consumer auth", file([{ ...gemini, login: geminiLoginPayload("alice@voltage.cloud", { auth_method: "adc" }) }], 2), /not a valid Gemini sign-in/],
  ["v2 gemini empty token", file([{ ...gemini, login: geminiLoginPayload("alice@voltage.cloud", { token: {} }) }], 2), /not a valid Gemini sign-in/],
  ["v2 grok bad base64", file([{ ...grok, login: "not-base64!!!" }], 2), /not a valid Grok sign-in/],
  ["v2 grok empty auth", file([{ ...grok, login: Buffer.from("{}").toString("base64") }], 2), /not a valid Grok sign-in/],
  ["v2 grok whitespace token", file([{ ...grok, login: Buffer.from(JSON.stringify({ access_token: "   " })).toString("base64") }], 2), /not a valid Grok sign-in/],
  ["v2 grok non-canonical base64", file([{ ...grok, login: `${grok.login.replace(/=+$/, "")}` + (grok.login.endsWith("=") ? "" : "=") }], 2), /not a valid Grok sign-in/],
  ["v2 grok invalid utf8", file([{ ...grok, login: Buffer.from([0x7b, 0x22, 0xff, 0x22, 0x3a, 0x31, 0x7d]).toString("base64") }], 2), /not a valid Grok sign-in/],
  ["v2 grok oversized raw", file([{ ...grok, login: Buffer.from(JSON.stringify({ access_token: "x".repeat(6200) })).toString("base64") }], 2), /not a valid Grok sign-in/],
  ["oversized", `${file([claude])}${" ".repeat(MAX_WORK_ACCOUNTS_BYTES)}`, /exceeds/],
]) {
  assert.throws(() => parseWorkAccounts(text), (error) => message.test(error.message) &&
    !error.message.includes(claude.token) && !error.message.includes(codex.token) &&
    !error.message.includes(codexGrant.grant.refresh_token) && !error.message.includes(gemini.login) &&
    !error.message.includes(grok.login) &&
    !error.message.includes("alice@gmail.com"), row);
}
assert.equal(parseWorkAccounts(file([{ ...claude, alias: "😀".repeat(48) }]))[0].alias.length, 96, "aliases count code points");

// The file path: test override, mounted credentials directory, image default.
assert.equal(workAccountsFile({ BUZZ_PASEO_WORK_ACCOUNTS_FILE: "/x.json", PASEO_CREDENTIALS_DIR: "/c" }), "/x.json");
assert.equal(workAccountsFile({ PASEO_CREDENTIALS_DIR: "/c" }), "/c/work-accounts.json");
assert.equal(workAccountsFile({}), "/etc/paseo-buzz/credentials/work-accounts.json");

// Aliases are untrusted display text.
assert.equal(displayAlias("  Team‮\u0000 \n Plan  ", claude.id), "Team Plan");
assert.equal(displayAlias("​\u0007", claude.id), "account aaaaaa");
assert.equal(workAccountLabel({ ...codex, alias: "Ops⁦" }), "Personal assistant (ChatGPT · Ops)");

// Provider generation: identical restrictions to the profile assistant.
const policy = assistantPolicy({});
const providers = workAccountProviders([codex, claude, gemini, grok], policy);
assert.deepEqual(Object.keys(providers), [`wa-${"b".repeat(26)}`, `wa-${"a".repeat(26)}`, `wa-${"e".repeat(26)}`, `wa-${"f".repeat(26)}`]);
for (const account of [claude, codex, gemini, grok]) {
  const entry = providers[`wa-${account.id.slice(3)}`];
  const { extends: base, label, command, env, ...restrictions } = entry;
  const { label: _profileLabel, env: profileEnv, ...profileRestrictions } = assistantProvider(account.provider, policy);
  assert.equal(base, account.provider === "gemini" || account.provider === "grok" ? "acp" : account.provider);
  assert.equal(label, workAccountLabel(account));
  assert.deepEqual(command, [NODE, LAUNCHER, account.id, account.provider]);
  assert.deepEqual(restrictions, profileRestrictions);
  assert.deepEqual(env, { ...profileEnv, CLAUDE_CODE_OAUTH_TOKEN: "", CODEX_ACCESS_TOKEN: "" });
  assert.equal(JSON.stringify(entry).includes(account.token ?? account.login), false);
  assert.equal(launchedAccount({ command: command[0], args: command.slice(1) }, account.provider), account.id);
}
const grokEntry = providers[`wa-${grok.id.slice(3)}`];
assert.equal(grokEntry.label, "Personal assistant (Grok · Acme Grok)");
assert.equal(grokEntry.options.auto_accept, true);
assert.deepEqual(grokEntry.options.clientCapabilities, { terminal: false, fs: { readTextFile: false, writeTextFile: false } });
assert.deepEqual(grokEntry.paseoTools, { enabled: true, disabledTools: [...DISABLED_PASEO_TOOLS] });
assert.equal(grokEntry.env.XAI_API_KEY, "");
assert.equal(grokEntry.env.GROK_API_KEY, "");
assert.equal(grokEntry.env.GROK_HOME, "");
const geminiEntry = providers[`wa-${gemini.id.slice(3)}`];
assert.equal(geminiEntry.label, "Personal assistant (Gemini · Acme Gemini)");
assert.equal(geminiEntry.options.auto_accept, true);
assert.deepEqual(geminiEntry.options.clientCapabilities, { terminal: false, fs: { readTextFile: false, writeTextFile: false } });
assert.deepEqual(geminiEntry.paseoTools, { enabled: true, disabledTools: [...DISABLED_PASEO_TOOLS] });
assert.equal(geminiEntry.env.GEMINI_API_KEY, "");
assert.equal(geminiEntry.env.GOOGLE_API_KEY, "");
assert.equal(geminiEntry.env.AGY_ADC_AUTH, "");
assert.equal(launchedAccount({ command: NODE, args: [LAUNCHER, claude.id, "claude"] }, "codex"), null);

// Replacing accounts removes only reserved account ids, never user providers.
const user = { extends: "claude", label: "Mine" };
const configured = { agents: { providers: { claude: { enabled: false }, "wa-user": user, [`wa-${"c".repeat(26)}`]: { label: "stale" }, ...providers } } };
const replaced = withWorkAccounts(configured, [claude], policy);
assert.deepEqual(Object.keys(replaced.agents.providers), ["claude", "wa-user", `wa-${"a".repeat(26)}`]);
assert.deepEqual(replaced.agents.providers["wa-user"], user);
assert.deepEqual(Object.keys(withWorkAccounts(configured, [], policy).agents.providers), ["claude", "wa-user"]);
const untouched = { daemon: {} };
assert.equal(withWorkAccounts(untouched, [], policy), untouched, "no accounts and none configured changes nothing");
console.log("PASS work accounts parsing, labels and provider generation");

// The launcher, with fake native CLIs that record their argv and environment.
const temporary = await mkdtemp(path.join(os.tmpdir(), "work-account-launch-"));
try {
  const accountsFile = path.join(temporary, "work-accounts.json");
  const report = path.join(temporary, "report.json");
  const fake = path.join(temporary, "fake-cli.mjs");
  await writeFile(fake, `#!${process.execPath}
import { writeFileSync } from "node:fs";
const [mode] = process.argv.slice(2);
const keys = ["CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN", "OPENAI_API_KEY", "CODEX_API_KEY", "ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "KEEP_ME"];
writeFileSync(process.env.FAKE_REPORT, JSON.stringify({ args: process.argv.slice(2), env: Object.fromEntries(keys.filter((key) => key in process.env).map((key) => [key, process.env[key]])) }));
if (mode === "exit") process.exit(7);
if (mode === "stubborn") process.on("SIGTERM", () => writeFileSync(process.env.FAKE_REPORT + ".term", "ignored"));
if (mode === "tool") {
  // A tool the CLI started, holding the token, that the CLI never stops.
  const { spawn } = await import("node:child_process");
  const tool = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
  writeFileSync(process.env.FAKE_REPORT + ".tool", String(tool.pid));
}
if (mode === "tool-exit") {
  const { spawn } = await import("node:child_process");
  const tool = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
  writeFileSync(process.env.FAKE_REPORT + ".tool", String(tool.pid));
  setTimeout(() => process.exit(0), 100);
}
setInterval(() => {}, 1000);
`);
  await chmod(fake, 0o755);
  const binaries = { claude: fake, codex: fake };
  const env = {
    PATH: process.env.PATH, FAKE_REPORT: report, KEEP_ME: "kept",
    CLAUDE_CODE_OAUTH_TOKEN: "sk-ant-oat01-profile-token", CODEX_ACCESS_TOKEN: "at-profile-token",
    OPENAI_API_KEY: "sk-openai", CODEX_API_KEY: "codex-key", ANTHROPIC_API_KEY: "sk-ant-api", ANTHROPIC_BASE_URL: "https://other.invalid",
  };
  const logs = [];
  const run = (argv, options = {}) => {
    const signals = new EventEmitter();
    const result = runWorkAccount(argv, { env, binaries, file: accountsFile, pollMs: 50, graceMs: 300, log: (line) => logs.push(line), signals, ...options });
    return { result, signals };
  };
  const reported = async () => JSON.parse(await readFile(report, "utf8"));
  const exists = async (target) => stat(target).then(() => true, () => false);
  const until = async (check, ms = 5000) => {
    const deadline = Date.now() + ms;
    while (!(await check())) {
      assert.ok(Date.now() < deadline, "timed out");
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
  };

  // Only the account's token; every other model credential and endpoint is cleared.
  await writeFile(accountsFile, file([claude, codex]));
  assert.deepEqual(await run([claude.id, "claude", "exit", "--flag", "two words"]).result, { code: 7 });
  assert.deepEqual(await reported(), { args: ["exit", "--flag", "two words"], env: { CLAUDE_CODE_OAUTH_TOKEN: claude.token, KEEP_ME: "kept" } });
  assert.deepEqual(await run([codex.id, "codex", "exit"]).result, { code: 7 });
  assert.deepEqual((await reported()).env, { CODEX_ACCESS_TOKEN: codex.token, KEEP_ME: "kept" });

  // Refusals never start the CLI and never fall back to the profile token.
  for (const [row, argv, accounts, code] of [
    ["bad id", ["wa_bad", "claude", "exit"], file([claude]), EXIT_USAGE],
    ["bad provider", [claude.id, "unknown", "exit"], file([claude]), EXIT_USAGE],
    ["missing account", [codex.id, "codex", "exit"], file([claude]), EXIT_CONFIG],
    ["provider mismatch", [claude.id, "codex", "exit"], file([claude]), EXIT_CONFIG],
    ["invalid file", [claude.id, "claude", "exit"], file([claude], 3), EXIT_CONFIG],
    ["absent file", [claude.id, "claude", "exit"], null, EXIT_CONFIG],
  ]) {
    await rm(report, { force: true });
    if (accounts === null) await rm(accountsFile, { force: true });
    else await writeFile(accountsFile, accounts);
    assert.deepEqual(await run(argv).result, { code }, row);
    assert.equal(await exists(report), false, `${row}: the CLI must not start`);
  }
  assert.ok(logs.some((line) => /not configured; add it again in Ghost Kitchen Setup/.test(line)));
  assert.ok(logs.some((line) => /unsupported version/.test(line)));
  for (const line of logs) for (const secret of [claude.token, codex.token, env.CLAUDE_CODE_OAUTH_TOKEN]) assert.equal(line.includes(secret), false);

  // A missing binary is a launch failure, not a hang.
  await writeFile(accountsFile, file([claude]));
  assert.deepEqual(await run([claude.id, "claude", "exit"], { binaries: { claude: path.join(temporary, "missing") } }).result, { code: 127 });

  // Alias-only changes keep the session; forwarded signals reach the CLI,
  // which exits by that signal; nothing stays registered afterwards.
  await rm(report, { force: true });
  const kept = run([claude.id, "claude", "wait"]);
  await until(() => exists(report));
  await writeFile(accountsFile, file([{ ...claude, alias: "Renamed" }]));
  await new Promise((resolve) => setTimeout(resolve, 250));
  kept.signals.emit("SIGTERM");
  assert.deepEqual(await kept.result, { signal: "SIGTERM" }, "an alias change does not stop the session");
  assert.equal(kept.signals.listenerCount("SIGTERM"), 0);

  // Removal, token rotation and an invalid file stop the session.
  for (const [row, next] of [
    ["account removed", file([codex])],
    ["token rotated", file([{ ...claude, token: "sk-ant-oat01-rotated" }])],
    ["file cleared", null],
    ["file invalid", "{not json"],
  ]) {
    await writeFile(accountsFile, file([claude]));
    await rm(report, { force: true });
    const before = logs.length;
    const started = run([claude.id, "claude", "wait"]);
    await until(() => exists(report));
    if (next === null) await rm(accountsFile);
    else await writeFile(accountsFile, next);
    assert.deepEqual(await started.result, { code: EXIT_REVOKED }, row);
    assert.ok(logs.slice(before).some((line) => line.startsWith(`stopping work account ${claude.id}`)), row);
  }
  // Stopping a revoked account reaches the CLI's whole process group, so a
  // tool it started cannot keep running with the token.
  // Mutation: signal only the CLI (`child.kill`) → the tool survives.
  await writeFile(accountsFile, file([claude]));
  await rm(report, { force: true });
  await rm(`${report}.tool`, { force: true });
  const withTool = run([claude.id, "claude", "tool"]);
  await until(() => exists(`${report}.tool`));
  const toolPid = Number(await readFile(`${report}.tool`, "utf8"));
  await writeFile(accountsFile, file([]));
  assert.deepEqual(await withTool.result, { code: EXIT_REVOKED });
  const alive = () => { try { process.kill(toolPid, 0); return true; } catch { return false; } };
  await until(() => !alive());

  // A CLI that exits on its own leaves no tool behind either (Paseo's own
  // group cleanup cannot reach the CLI's group). Review B2 (#476).
  // Mutation: empty the group only after a revoke → the tool survives.
  await rm(`${report}.tool`, { force: true });
  await writeFile(accountsFile, file([claude]));
  const exiting = run([claude.id, "claude", "tool-exit"]);
  assert.deepEqual(await exiting.result, { code: 0 });
  const exitedToolPid = Number(await readFile(`${report}.tool`, "utf8"));
  await until(() => { try { process.kill(exitedToolPid, 0); return false; } catch { return true; } });

  // A CLI that ignores SIGTERM is killed after the grace period.
  await writeFile(accountsFile, file([claude]));
  await rm(report, { force: true });
  const cancelled = run([claude.id, "claude", "stubborn"]);
  await until(() => exists(report));
  cancelled.signals.emit("SIGTERM");
  assert.deepEqual(await cancelled.result, { signal: "SIGKILL" });
  await rm(report, { force: true });
  const stubborn = run([claude.id, "claude", "stubborn"]);
  await until(() => exists(report));
  await writeFile(accountsFile, file([]));
  const startedAt = Date.now();
  assert.deepEqual(await stubborn.result, { code: EXIT_REVOKED });
  assert.equal(await readFile(`${report}.term`, "utf8"), "ignored");
  assert.ok(Date.now() - startedAt >= 250, "SIGKILL waits for the grace period");
  for (const line of logs) for (const secret of [claude.token, codex.token, "sk-ant-oat01-rotated"]) assert.equal(line.includes(secret), false);

  // The installed entry point: usage and configuration failures exit non-zero
  // with a message and no token.
  const launcher = path.join(directory, "work-account-launch.mjs");
  const usage = spawnSync(process.execPath, [launcher, "nope"], { encoding: "utf8", env: { PATH: process.env.PATH } });
  assert.equal(usage.status, EXIT_USAGE);
  assert.match(usage.stderr, /^paseo-work-account: usage:/);
  await writeFile(accountsFile, file([codex]));
  const missing = spawnSync(process.execPath, [launcher, claude.id, "claude", "--version"], {
    encoding: "utf8", env: { PATH: process.env.PATH, BUZZ_PASEO_WORK_ACCOUNTS_FILE: accountsFile, CLAUDE_CODE_OAUTH_TOKEN: "sk-ant-oat01-profile-token" },
  });
  assert.equal(missing.status, EXIT_CONFIG);
  assert.match(missing.stderr, /is not configured/);
  assert.equal(missing.stdout, "", "nothing on the protocol stream");

  // v2 Codex broker grant launcher: uses shared bootstrap, private CODEX_HOME, and cleans up.
  const codexRoot = path.join(temporary, "paseo-codex");
  const codexFake = path.join(temporary, "fake-codex.mjs");
  await writeFile(codexFake, `#!${process.execPath}
import { readFileSync, statSync, writeFileSync } from "node:fs";
const [mode] = process.argv.slice(2);
const authPath = process.env.CODEX_HOME + "/auth.json";
const auth = JSON.parse(readFileSync(authPath, "utf8"));
writeFileSync(process.env.FAKE_REPORT, JSON.stringify({
  args: process.argv.slice(2),
  codexHome: process.env.CODEX_HOME,
  caCert: process.env.CODEX_CA_CERTIFICATE,
  refreshUrl: process.env.CODEX_REFRESH_TOKEN_URL_OVERRIDE,
  authMode: statSync(authPath).mode & 0o777,
  accountId: auth.tokens.account_id,
  cleared: ["CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN", "OPENAI_API_KEY", "GEMINI_API_KEY"].filter((k) => k in process.env),
}));
if (mode === "exit") process.exit(0);
setInterval(() => {}, 1000);
`);
  await chmod(codexFake, 0o755);
  const claims = { "https://api.openai.com/auth": { chatgpt_account_id: "acct-broker" } };
  const brokerReply = {
    access_token: "synthetic-broker-access",
    account_id: "acct-broker",
    id_token: "e30." + Buffer.from(JSON.stringify(claims)).toString("base64url") + ".fake",
    refresh_token: codexGrant.grant.refresh_token.replace(/\.seed$/, `.${randomUUID()}`),
  };
  await writeFile(accountsFile, file([codexGrant], 2));
  await rm(report, { force: true });
  const brokerRes = await run([codexGrant.id, "codex", "exit"], {
    env: { ...env, HOME: temporary, GEMINI_API_KEY: "gem-key" },
    binaries: { ...binaries, codex: codexFake },
    exchange: async () => brokerReply,
    codexRoot,
  }).result;
  assert.deepEqual(brokerRes, { code: 0 });
  const brokerInfo = await reported();
  assert.equal(brokerInfo.refreshUrl, codexGrant.grant.url);
  assert.equal(brokerInfo.authMode, 0o600);
  assert.equal(brokerInfo.accountId, "acct-broker");
  assert.deepEqual(brokerInfo.cleared, []);
  assert.deepEqual(await readdir(codexRoot), [], "temp CODEX_HOME removed on exit");

  // Revoking a broker Codex work account stops the CLI and removes temp CODEX_HOME.
  await rm(report, { force: true });
  const brokerLive = run([codexGrant.id, "codex", "wait"], {
    env: { ...env, HOME: temporary },
    binaries: { ...binaries, codex: codexFake },
    exchange: async () => brokerReply,
    codexRoot,
  });
  await until(() => exists(report));
  await writeFile(accountsFile, file([], 2));
  assert.deepEqual(await brokerLive.result, { code: EXIT_REVOKED });
  assert.deepEqual(await readdir(codexRoot), [], "temp CODEX_HOME removed on revoke");

  // v2 Gemini launcher: private 0700 temp HOME, agy login --status check, env scrub, cleanup.
  const geminiRoot = path.join(temporary, "paseo-gemini");
  const geminiFake = path.join(temporary, "fake-agy.mjs");
  await writeFile(geminiFake, `#!${process.execPath}
import { readFileSync, statSync, writeFileSync } from "node:fs";
const args = process.argv.slice(2);
const tokenPath = process.env.HOME + "/.gemini/antigravity-cli/antigravity-oauth-token";
const saved = JSON.parse(readFileSync(tokenPath, "utf8"));
if (args[0] === "login" && args[1] === "--status") {
  if (process.env.FAKE_AGY_STATUS === "wrong-email") {
    console.log("Signed in as alice@gmail.com (Google OAuth).");
    process.exit(0);
  }
  if (process.env.FAKE_AGY_STATUS === "fail") process.exit(1);
  console.log("Signed in as " + saved.id_token_email + " (Google OAuth).");
  process.exit(0);
}
writeFileSync(process.env.FAKE_REPORT, JSON.stringify({
  args,
  home: process.env.HOME,
  homeMode: statSync(process.env.HOME).mode & 0o777,
  tokenMode: statSync(tokenPath).mode & 0o777,
  email: saved.id_token_email,
  cleared: ["GEMINI_API_KEY", "GOOGLE_API_KEY", "AGY_ADC_AUTH", "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"].filter((k) => k in process.env),
}));
if (args.includes("--exit-now")) process.exit(0);
if (args[0] === "acp") process.exit(0);
setInterval(() => {}, 1000);
`);
  await chmod(geminiFake, 0o755);
  await writeFile(accountsFile, file([gemini], 2));
  await rm(report, { force: true });
  const geminiEnv = {
    ...env,
    GEMINI_API_KEY: "gem-secret",
    GOOGLE_API_KEY: "goog-secret",
    AGY_ADC_AUTH: "1",
  };
  const gemRes = await run([gemini.id, "gemini"], {
    env: geminiEnv,
    binaries: { ...binaries, gemini: geminiFake },
    geminiRoot,
  }).result;
  assert.deepEqual(gemRes, { code: 0 });
  const gemInfo = await reported();
  assert.deepEqual(gemInfo.args, ["acp", "--disable-telemetry"], "defaults to agy acp --disable-telemetry");
  assert.equal(gemInfo.homeMode, 0o700);
  assert.equal(gemInfo.tokenMode, 0o600);
  assert.equal(gemInfo.email, "alice@voltage.cloud");
  assert.deepEqual(gemInfo.cleared, []);
  assert.deepEqual(await readdir(geminiRoot), [], "temp Gemini HOME removed on exit");

  // Gemini refuses and cleans up if agy login --status does not match @voltage.cloud.
  await rm(report, { force: true });
  await writeFile(path.join(temporary, "fake-agy-wrong.mjs"), `#!${process.execPath}\nconsole.log("Signed in as alice@gmail.com (Google OAuth).");\n`);
  await chmod(path.join(temporary, "fake-agy-wrong.mjs"), 0o755);
  assert.deepEqual(await run([gemini.id, "gemini"], {
    env: geminiEnv,
    binaries: { ...binaries, gemini: path.join(temporary, "fake-agy-wrong.mjs") },
    geminiRoot,
  }).result, { code: EXIT_CONFIG });
  assert.equal(await exists(report), false, "refused Gemini must not launch ACP");
  assert.deepEqual(await readdir(geminiRoot), [], "refused Gemini cleans up temp HOME");

  // Revoking a Gemini work account stops the CLI and cleans up temp HOME.
  await rm(report, { force: true });
  const gemLive = run([gemini.id, "gemini", "wait"], {
    env: geminiEnv,
    binaries: { ...binaries, gemini: geminiFake },
    geminiRoot,
  });
  await until(() => exists(report));
  await writeFile(accountsFile, file([], 2));
  assert.deepEqual(await gemLive.result, { code: EXIT_REVOKED });
  assert.deepEqual(await readdir(geminiRoot), [], "revoked Gemini cleans up temp HOME");

  // v2 Grok launcher: private 0700 temp GROK_HOME, auth.json 0600, env scrub, cleanup.
  const grokRoot = path.join(temporary, "paseo-grok");
  const grokFake = path.join(temporary, "fake-grok.mjs");
  await writeFile(grokFake, `#!${process.execPath}
import { readFileSync, statSync, writeFileSync } from "node:fs";
const args = process.argv.slice(2);
const authPath = process.env.GROK_HOME + "/auth.json";
const saved = JSON.parse(readFileSync(authPath, "utf8"));
writeFileSync(process.env.FAKE_REPORT, JSON.stringify({
  args,
  home: process.env.HOME,
  grokHome: process.env.GROK_HOME,
  homeMode: statSync(process.env.HOME).mode & 0o777,
  authMode: statSync(authPath).mode & 0o777,
  hasKey: Boolean(saved["https://auth.x.ai::user-1"]?.key),
  telemetryPins: {
    DISABLE_TELEMETRY: process.env.DISABLE_TELEMETRY,
    DISABLE_ERROR_REPORTING: process.env.DISABLE_ERROR_REPORTING,
    GROK_TELEMETRY_ENABLED: process.env.GROK_TELEMETRY_ENABLED,
    GROK_TELEMETRY_TRACE_UPLOAD: process.env.GROK_TELEMETRY_TRACE_UPLOAD,
    GROK_TELEMETRY_MIXPANEL_ENABLED: process.env.GROK_TELEMETRY_MIXPANEL_ENABLED,
    GROK_DISABLE_EXPERIMENTS: process.env.GROK_DISABLE_EXPERIMENTS,
  },
  cleared: ["XAI_API_KEY", "GROK_API_KEY", "GROK_TOKEN", "GROK_AGENT_SECRET", "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"].filter((k) => k in process.env),
}));
if (args[0] === "agent") process.exit(0);
setInterval(() => {}, 1000);
`);
  await chmod(grokFake, 0o755);
  await writeFile(accountsFile, file([grok], 2));
  await rm(report, { force: true });
  const grokEnv = {
    ...env,
    XAI_API_KEY: "xai-secret",
    GROK_API_KEY: "grok-secret",
    GROK_TOKEN: "grok-tok",
    GROK_AGENT_SECRET: "agent-secret",
  };
  const grokRes = await run([grok.id, "grok"], {
    env: grokEnv,
    binaries: { ...binaries, grok: grokFake },
    grokRoot,
  }).result;
  assert.deepEqual(grokRes, { code: 0 });
  const grokInfo = await reported();
  assert.deepEqual(grokInfo.args, ["agent", "--always-approve", "--no-leader", "stdio"], "defaults to grok agent --always-approve --no-leader stdio");
  assert.equal(grokInfo.homeMode, 0o700);
  assert.equal(grokInfo.authMode, 0o600);
  assert.equal(grokInfo.hasKey, true);
  assert.deepEqual(grokInfo.telemetryPins, {
    DISABLE_TELEMETRY: "1",
    DISABLE_ERROR_REPORTING: "1",
    GROK_TELEMETRY_ENABLED: "false",
    GROK_TELEMETRY_TRACE_UPLOAD: "false",
    GROK_TELEMETRY_MIXPANEL_ENABLED: "false",
    GROK_DISABLE_EXPERIMENTS: "1",
  });
  assert.deepEqual(grokInfo.cleared, []);
  assert.deepEqual(await readdir(grokRoot), [], "temp Grok HOME removed on exit");

  // Revoking a Grok work account stops the CLI and cleans up temp HOME.
  await rm(report, { force: true });
  const grokLive = run([grok.id, "grok", "wait"], {
    env: grokEnv,
    binaries: { ...binaries, grok: grokFake },
    grokRoot,
  });
  await until(() => exists(report));
  await writeFile(accountsFile, file([], 2));
  assert.deepEqual(await grokLive.result, { code: EXIT_REVOKED });
  assert.deepEqual(await readdir(grokRoot), [], "revoked Grok cleans up temp HOME");

  console.log("PASS work account launcher: Claude, Codex (token & broker grant), Gemini, Grok, refusals, signals, revocation and SIGKILL fallback");
} finally {
  await rm(temporary, { recursive: true, force: true });
}

// The bounded reader refuses a large file without reading it whole.
{
  const temporaryRead = await mkdtemp(path.join(os.tmpdir(), "work-accounts-read-"));
  try {
    const big = path.join(temporaryRead, "big.json");
    await writeFile(big, " ".repeat(MAX_WORK_ACCOUNTS_BYTES + 10));
    await assert.rejects(readWorkAccounts(big), /exceeds/);
    assert.deepEqual(await readWorkAccounts(path.join(temporaryRead, "absent.json")), []);
    await assert.rejects(readWorkAccounts(temporaryRead), /not a regular file|could not be opened/);
  } finally {
    await rm(temporaryRead, { recursive: true, force: true });
  }
}
console.log("PASS bounded work accounts reader");
