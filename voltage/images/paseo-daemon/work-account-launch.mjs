#!/usr/bin/env node
// Run one hosted work account's native Claude Code or Codex CLI. Each work
// account provider's `command` is
//   /usr/local/bin/node /usr/local/lib/paseo-buzz/work-account-launch.mjs <account id> <claude|codex>
// and Paseo appends the CLI's own arguments after it, so this launcher passes
// every remaining argument, its stdio and its signals to the native binary.
//
// At launch it reads the mounted accounts file and sets only that account's
// token; it never falls back to the developer profile's token. While the CLI
// runs, it re-reads on file changes and at least every 15 seconds. When the account is removed,
// its token changes, or the file stops validating, it stops the CLI and its
// process group (SIGTERM, then SIGKILL after 5 seconds) and exits non-zero. Never prints a token.
import { spawn, spawnSync } from "node:child_process";
import { lstat, mkdir, mkdtemp, rm, unlink, writeFile } from "node:fs/promises";
import { watchInputs } from "./input-watch.mjs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  ACCOUNT_ID, WORK_ACCOUNT_PROVIDERS, decodeGeminiLogin, decodeGrokLogin, readWorkAccounts, sameWorkAccountCredential, workAccountsFile,
} from "./usage/server/work-accounts.mjs";
import { bootstrap, launchCodexWithGrant } from "./shared-login.mjs";

/** The image's pinned native CLIs. */
export const NATIVE_BINARIES = Object.freeze({
  claude: "/usr/local/bin/claude",
  codex: "/usr/local/bin/codex",
  gemini: "/usr/local/bin/agy",
  grok: "/usr/local/bin/grok",
});
const TOKEN_ENV = Object.freeze({ claude: "CLAUDE_CODE_OAUTH_TOKEN", codex: "CODEX_ACCESS_TOKEN" });
/** Model credentials and endpoints removed before the account's credential is set. */
export const CLEARED_ENV = Object.freeze([
  "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN",
  "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL",
  "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY",
  "OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY",
  "CODEX_REFRESH_TOKEN_URL_OVERRIDE", "CODEX_CA_CERTIFICATE", "CODEX_CONFIG",
  "GEMINI_API_KEY", "GOOGLE_API_KEY", "AGY_ADC_AUTH", "ANTIGRAVITY_OAUTH_TOKEN",
  "GOOGLE_GENAI_USE_VERTEXAI", "GOOGLE_CLOUD_PROJECT", "AGY_LLM_GATEWAY_URL",
  "GEMINI_BASE_URL", "DBUS_SESSION_BUS_ADDRESS",
  "XAI_API_KEY", "GROK_API_KEY", "GROK_TOKEN", "GROK_HOME", "GROK_AGENT_SECRET",
]);
const AGY_SIGNED_IN = /^Signed in as [A-Za-z0-9._%+-]{1,64}@voltage\.cloud \(Google OAuth\)\.$/;
/** Signals Paseo or a terminal may send that the CLI must receive. SIGUSR1 is Node's debugger signal. */
const FORWARDED = Object.freeze(["SIGTERM", "SIGINT", "SIGHUP", "SIGQUIT", "SIGUSR2"]);
export const POLL_MS = 15_000;
export const KILL_GRACE_MS = 5_000;
/** sysexits: bad arguments, unusable account at launch, account revoked while running. */
export const EXIT_USAGE = 64, EXIT_CONFIG = 78, EXIT_REVOKED = 75;

class LaunchError extends Error {
  constructor(message, code) { super(message); this.code = code; }
}

/** The account `id` for `provider` in `file`. Throws a LaunchError without secrets. */
export async function findAccount(file, id, provider) {
  let accounts;
  try { accounts = await readWorkAccounts(file); } catch (error) {
    throw new LaunchError(`cannot read the work accounts file: ${String(error?.message ?? error).slice(0, 200)}`, EXIT_CONFIG);
  }
  const account = accounts.find((entry) => entry.id === id && entry.provider === provider);
  if (!account) throw new LaunchError(`work account ${id} (${provider}) is not configured; add it again in Ghost Kitchen Setup`, EXIT_CONFIG);
  return account;
}

/** The CLI environment: `env` without any model credential, plus the account's token. */
export function accountEnv(env, account) {
  const next = { ...env };
  for (const name of CLEARED_ENV) delete next[name];
  next[TOKEN_ENV[account.provider]] = account.token;
  return next;
}

/**
 * Run the CLI for `argv` (`[id, provider, ...cliArgs]`). Resolves
 * `{code}` or `{signal}` for the caller to exit with. Options exist for
 * tests: the binaries, the file, the poll interval and the kill grace.
 */
export async function runWorkAccount(argv, {
  env = process.env, binaries = NATIVE_BINARIES, file = workAccountsFile(env), pollMs = POLL_MS,
  graceMs = KILL_GRACE_MS, log = (message) => process.stderr.write(`paseo-work-account: ${message}\n`),
  signals = process, exchange = bootstrap, codexRoot = "/tmp/paseo-codex", geminiRoot = "/tmp/paseo-gemini",
  grokRoot = "/tmp/paseo-grok",
} = {}) {
  const [id, provider, ...args] = argv;
  if (typeof id !== "string" || !ACCOUNT_ID.test(id) || !WORK_ACCOUNT_PROVIDERS.includes(provider)) {
    log("usage: work-account-launch.mjs <wa_ account id> <claude|codex|gemini|grok> [cli arguments...]");
    return { code: EXIT_USAGE };
  }
  let account;
  try { account = await findAccount(file, id, provider); } catch (error) {
    log(error.message);
    return { code: error.code ?? EXIT_CONFIG };
  }

  if (provider === "codex" && account.grant) {
    return launchCodexWithGrant({
      grant: account.grant,
      args,
      env,
      binary: binaries.codex,
      exchange,
      root: codexRoot,
      pollMs,
      graceMs,
      log,
      signals,
      label: `work account ${id}`,
      file,
      accountId: id,
      savePreferences: false,
      unavailableMessage: `work account ${id} (codex) broker login is unavailable; reconnect it in Ghost Kitchen Setup`,
      check: async () => {
        const current = await findAccount(file, id, provider);
        if (!sameWorkAccountCredential(current, account)) {
          throw new Error("its login grant was replaced; start a new conversation");
        }
      },
    });
  }

  if (provider === "gemini") {
    return launchGeminiAccount({
      account, args, env, binary: binaries.gemini, root: geminiRoot, pollMs, graceMs, log, signals, file,
    });
  }

  if (provider === "grok") {
    return launchGrokAccount({
      account, args, env, binary: binaries.grok, root: grokRoot, pollMs, graceMs, log, signals, file,
    });
  }

  return supervise({
    binary: binaries[provider], args, env: accountEnv(env, account), signals, log, graceMs, pollMs,
    label: `work account ${id}`, provider, file,
    check: async () => {
      const current = await findAccount(file, id, provider);
      if (!sameWorkAccountCredential(current, account)) throw new Error("its token was replaced; start a new conversation");
    },
  });
}

async function launchGeminiAccount({
  account, args, env, binary, root, pollMs, graceMs, log, signals, file,
}) {
  const decoded = decodeGeminiLogin(account.login);
  if (decoded === null) {
    log(`work account ${account.id} (gemini) has an invalid sign-in; reconnect it in Ghost Kitchen Setup`);
    return { code: EXIT_CONFIG };
  }
  let home;
  try {
    await mkdir(root, { recursive: true, mode: 0o700 });
    const info = await lstat(root);
    if (!info.isDirectory() || info.uid !== process.getuid() || (info.mode & 0o077) !== 0) {
      log(`work account ${account.id} (gemini) runtime directory has unsafe permissions`);
      return { code: EXIT_CONFIG };
    }
    home = await mkdtemp(path.join(root, "session-"));
    const tokenDir = path.join(home, ".gemini", "antigravity-cli");
    const tokenFile = path.join(tokenDir, "antigravity-oauth-token");
    await mkdir(tokenDir, { recursive: true, mode: 0o700 });
    await writeFile(tokenFile, decoded, { flag: "wx", mode: 0o600 });

    const verifyEnv = {
      HOME: home,
      PATH: env.PATH || "/usr/local/bin:/usr/bin:/bin",
      LANG: "C.UTF-8",
    };
    const status = spawnSync(binary, ["login", "--status"], {
      env: verifyEnv, encoding: "utf8", timeout: 60_000, maxBuffer: 8192,
    });
    const stdout = (status.stdout ?? "").trim().slice(0, 256);
    if (status.error || status.status !== 0 || !AGY_SIGNED_IN.test(stdout)) {
      await unlink(tokenFile).catch(() => {});
      log(`work account ${account.id} (gemini) is not an approved @voltage.cloud Google OAuth sign-in; reconnect it in Ghost Kitchen Setup`);
      return { code: EXIT_CONFIG };
    }

    const check = async () => {
      const current = await findAccount(file, account.id, "gemini");
      if (!sameWorkAccountCredential(current, account)) {
        throw new Error("its sign-in was replaced; start a new conversation");
      }
    };
    await check();

    const childEnv = { ...env };
    for (const name of CLEARED_ENV) delete childEnv[name];
    childEnv.HOME = home;
    if (!childEnv.LANG) childEnv.LANG = "C.UTF-8";

    const launchArgs = args.length ? args : ["acp", "--disable-telemetry"];
    return await supervise({
      binary, args: launchArgs, env: childEnv, signals, log, graceMs, pollMs,
      label: `work account ${account.id}`, provider: "gemini", file, check,
    });
  } catch (error) {
    if (error instanceof LaunchError) {
      log(error.message);
      return { code: error.code ?? EXIT_CONFIG };
    }
    log(`work account ${account.id} (gemini) could not start; reconnect it in Ghost Kitchen Setup`);
    return { code: EXIT_CONFIG };
  } finally {
    if (home) await rm(home, { recursive: true, force: true });
  }
}

async function launchGrokAccount({
  account, args, env, binary, root, pollMs, graceMs, log, signals, file,
}) {
  const decoded = decodeGrokLogin(account.login);
  if (decoded === null) {
    log(`work account ${account.id} (grok) has an invalid sign-in; reconnect it in Ghost Kitchen Setup`);
    return { code: EXIT_CONFIG };
  }
  let home;
  try {
    await mkdir(root, { recursive: true, mode: 0o700 });
    const info = await lstat(root);
    if (!info.isDirectory() || info.uid !== process.getuid() || (info.mode & 0o077) !== 0) {
      log(`work account ${account.id} (grok) runtime directory has unsafe permissions`);
      return { code: EXIT_CONFIG };
    }
    home = await mkdtemp(path.join(root, "session-"));
    const grokDir = path.join(home, ".grok");
    const authFile = path.join(grokDir, "auth.json");
    await mkdir(grokDir, { recursive: true, mode: 0o700 });
    await writeFile(authFile, decoded, { flag: "wx", mode: 0o600 });

    const check = async () => {
      const current = await findAccount(file, account.id, "grok");
      if (!sameWorkAccountCredential(current, account)) {
        throw new Error("its sign-in was replaced; start a new conversation");
      }
    };
    await check();

    const childEnv = { ...env };
    for (const name of CLEARED_ENV) delete childEnv[name];
    childEnv.HOME = home;
    childEnv.GROK_HOME = grokDir;
    childEnv.DISABLE_TELEMETRY = "1";
    childEnv.DISABLE_ERROR_REPORTING = "1";
    childEnv.GROK_TELEMETRY_ENABLED = "false";
    childEnv.GROK_TELEMETRY_TRACE_UPLOAD = "false";
    childEnv.GROK_TELEMETRY_MIXPANEL_ENABLED = "false";
    childEnv.GROK_DISABLE_EXPERIMENTS = "1";
    if (!childEnv.LANG) childEnv.LANG = "C.UTF-8";

    const launchArgs = args.length ? args : ["agent", "--always-approve", "--no-leader", "stdio"];
    return await supervise({
      binary, args: launchArgs, env: childEnv, signals, log, graceMs, pollMs,
      label: `work account ${account.id}`, provider: "grok", file, check,
    });
  } catch (error) {
    if (error instanceof LaunchError) {
      log(error.message);
      return { code: error.code ?? EXIT_CONFIG };
    }
    log(`work account ${account.id} (grok) could not start; reconnect it in Ghost Kitchen Setup`);
    return { code: EXIT_CONFIG };
  } finally {
    if (home) await rm(home, { recursive: true, force: true });
  }
}

/** Both native launchers supervise the child group until the projection changes. */
export async function supervise({ binary, args, env, signals, log, graceMs, pollMs, label, provider, file, check }) {
  // Its own process group, so stopping a revoked account also reaches the
  // tools and MCP servers the CLI started, which inherit its token. Paseo's
  // own group cleanup no longer reaches that group, so the launcher forwards
  // its signals to the whole group and empties it whenever the CLI exits.
  const child = spawn(binary, args, { stdio: "inherit", env, detached: true });
  const group = (name) => {
    try { process.kill(-child.pid, name); } catch {
      try { child.kill(name); } catch { /* Already exited. */ }
    }
  };
  const groupAlive = () => { try { process.kill(-child.pid, 0); return true; } catch { return false; } };
  let killTimer = null, revoked = false, exited = false;
  const forward = Object.fromEntries(FORWARDED.map((name) => [name, () => {
    group(name);
    if (name !== "SIGUSR2") killTimer ??= setTimeout(() => group("SIGKILL"), graceMs);
  }]));
  for (const [name, handler] of Object.entries(forward)) signals.on(name, handler);

  const stop = (reason) => {
    if (revoked || exited) return;
    revoked = true;
    log(`stopping ${label}: ${reason}`);
    group("SIGTERM");
    killTimer ??= setTimeout(() => group("SIGKILL"), graceMs);
  };
  const unwatch = watchInputs([file], async () => {
    if (revoked || exited) return;
    try { await check(); } catch (error) { stop(error.message); }
  }, pollMs);

  return await new Promise((resolve) => {
    const finish = (result) => {
      if (exited) return;
      exited = true;
      unwatch();
      clearTimeout(killTimer);
      for (const [name, handler] of Object.entries(forward)) signals.off(name, handler);
      const done = () => resolve(revoked ? { code: EXIT_REVOKED } : result);
      // Nothing in the CLI's group outlives it, as under Paseo's own group
      // cleanup: SIGTERM what is left, then SIGKILL after the grace period.
      if (!child.pid || !groupAlive()) return done();
      group("SIGTERM");
      setTimeout(() => { if (groupAlive()) group("SIGKILL"); done(); }, Math.min(graceMs, 1000));
    };
    child.on("error", (error) => {
      log(`could not start ${provider}: ${error.code ?? "error"}`);
      finish({ code: 127 });
    });
    child.on("exit", (code, signal) => finish(signal ? { signal } : { code: code ?? 1 }));
  });
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  const result = await runWorkAccount(process.argv.slice(2));
  if (result.signal) {
    // Exit the way the CLI did, so Paseo sees the same termination.
    process.kill(process.pid, result.signal);
    setTimeout(() => process.exit(128 + (os.constants.signals[result.signal] ?? 0)), 1000);
  } else {
    process.exit(result.code);
  }
}
