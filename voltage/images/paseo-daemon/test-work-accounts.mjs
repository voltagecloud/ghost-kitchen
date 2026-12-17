// Hosted work accounts: file validation, provider generation and the account
// launcher with fake native CLIs. All tokens are synthetic.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { EventEmitter } from "node:events";
import { chmod, mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  LAUNCHER, MAX_WORK_ACCOUNTS_BYTES, NODE, displayAlias, launchedAccount, parseWorkAccounts, readWorkAccounts,
  workAccountLabel, workAccountsFile,
} from "./usage/server/work-accounts.mjs";
import { assistantPolicy, assistantProvider, withWorkAccounts, workAccountProviders } from "./assistant-providers.mjs";
import { EXIT_CONFIG, EXIT_REVOKED, EXIT_USAGE, runWorkAccount } from "./work-account-launch.mjs";

const directory = path.dirname(fileURLToPath(import.meta.url));
const id = (letter) => `wa_${letter.repeat(26)}`;
const claude = { id: id("a"), provider: "claude", alias: "Acme Claude", token: "sk-ant-oat01-synthetic-claude" };
const codex = { id: id("b"), provider: "codex", alias: "Acme GPT", token: "at-synthetic-codex" };
const file = (accounts, version = 1) => JSON.stringify({ version, accounts });

// Parsing: strict shape, bounded size, and no value in any error.
assert.deepEqual(parseWorkAccounts(file([codex, claude])), [codex, claude], "file order is kept");
assert.deepEqual(parseWorkAccounts(file([])), []);
for (const [row, text, message] of [
  ["not JSON", `{"version":1,"accounts":[{"token":"${claude.token}"`, /not valid JSON/],
  ["unknown version", file([claude], 2), /unsupported version/],
  ["extra top-level key", JSON.stringify({ version: 1, accounts: [], extra: 1 }), /only version and accounts/],
  ["accounts not an array", JSON.stringify({ version: 1, accounts: {} }), /array of at most 32/],
  ["too many accounts", file(Array.from({ length: 33 }, () => codex)), /at most 32/],
  ["unknown provider", file([{ ...claude, provider: "gemini" }]), /provider is not supported/],
  ["bad id", file([{ ...claude, id: "wa_UPPER" }]), /id is invalid/],
  ["duplicate id", file([claude, { ...codex, id: claude.id }]), /id is duplicated/],
  ["extra account key", file([{ ...claude, extra: true }]), /only id, provider, alias and token/],
  ["empty alias", file([{ ...claude, alias: "" }]), /alias must have 1 to 48/],
  ["long alias", file([{ ...claude, alias: "x".repeat(49) }]), /alias must have 1 to 48/],
  ["wrong token kind", file([{ ...claude, token: codex.token }]), /not a valid Claude token/],
  ["codex token prefix", file([{ ...codex, token: "sk-ant-oat01-x" }]), /not a valid ChatGPT token/],
  ["token whitespace", file([{ ...codex, token: "at-a b" }]), /token is not valid|not a valid ChatGPT token/],
  ["bare prefix", file([{ ...codex, token: "at-" }]), /not a valid ChatGPT token/],
  ["oversized", `${file([claude])}${" ".repeat(MAX_WORK_ACCOUNTS_BYTES)}`, /exceeds/],
]) {
  assert.throws(() => parseWorkAccounts(text), (error) => message.test(error.message) &&
    !error.message.includes(claude.token) && !error.message.includes(codex.token), row);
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
const providers = workAccountProviders([codex, claude], policy);
assert.deepEqual(Object.keys(providers), [`wa-${"b".repeat(26)}`, `wa-${"a".repeat(26)}`]);
for (const account of [claude, codex]) {
  const entry = providers[`wa-${account.id.slice(3)}`];
  const { extends: base, label, command, env, ...restrictions } = entry;
  const { label: _profileLabel, env: profileEnv, ...profileRestrictions } = assistantProvider(account.provider, policy);
  assert.equal(base, account.provider);
  assert.equal(label, workAccountLabel(account));
  assert.deepEqual(command, [NODE, LAUNCHER, account.id, account.provider]);
  assert.deepEqual(restrictions, profileRestrictions);
  assert.deepEqual(env, { ...profileEnv, CLAUDE_CODE_OAUTH_TOKEN: "", CODEX_ACCESS_TOKEN: "" });
  assert.equal(JSON.stringify(entry).includes(account.token), false);
  assert.equal(launchedAccount({ command: command[0], args: command.slice(1) }, account.provider), account.id);
}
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
    ["bad provider", [claude.id, "gemini", "exit"], file([claude]), EXIT_USAGE],
    ["missing account", [codex.id, "codex", "exit"], file([claude]), EXIT_CONFIG],
    ["provider mismatch", [claude.id, "codex", "exit"], file([claude]), EXIT_CONFIG],
    ["invalid file", [claude.id, "claude", "exit"], file([claude], 2), EXIT_CONFIG],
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
  console.log("PASS work account launcher: token isolation, refusals, signals, revocation and SIGKILL fallback");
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
