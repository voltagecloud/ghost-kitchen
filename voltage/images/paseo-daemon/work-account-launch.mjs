#!/usr/bin/env node
// Run one hosted work account's native Claude Code or Codex CLI. Each work
// account provider's `command` is
//   /usr/local/bin/node /usr/local/lib/paseo-buzz/work-account-launch.mjs <account id> <claude|codex>
// and Paseo appends the CLI's own arguments after it, so this launcher passes
// every remaining argument, its stdio and its signals to the native binary.
//
// At launch it reads the mounted accounts file and sets only that account's
// token; it never falls back to the developer profile's token. While the CLI
// runs, it re-reads the file every 15 seconds. When the account is removed,
// its token changes, or the file stops validating, it stops the CLI and its
// process group (SIGTERM, then SIGKILL after 5 seconds) and exits non-zero. Never prints a token.
import { spawn } from "node:child_process";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { ACCOUNT_ID, WORK_ACCOUNT_PROVIDERS, readWorkAccounts, workAccountsFile } from "./usage/server/work-accounts.mjs";

/** The image's pinned native CLIs. */
export const NATIVE_BINARIES = Object.freeze({ claude: "/usr/local/bin/claude", codex: "/usr/local/bin/codex" });
const TOKEN_ENV = Object.freeze({ claude: "CLAUDE_CODE_OAUTH_TOKEN", codex: "CODEX_ACCESS_TOKEN" });
/** Model credentials and endpoints removed before the account's token is set. */
export const CLEARED_ENV = Object.freeze([
  "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN",
  "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL",
  "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY",
  "OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY",
  "CODEX_REFRESH_TOKEN_URL_OVERRIDE", "CODEX_CA_CERTIFICATE", "CODEX_CONFIG",
]);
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
  signals = process,
} = {}) {
  const [id, provider, ...args] = argv;
  if (typeof id !== "string" || !ACCOUNT_ID.test(id) || !WORK_ACCOUNT_PROVIDERS.includes(provider)) {
    log("usage: work-account-launch.mjs <wa_ account id> <claude|codex> [cli arguments...]");
    return { code: EXIT_USAGE };
  }
  let account;
  try { account = await findAccount(file, id, provider); } catch (error) {
    log(error.message);
    return { code: error.code ?? EXIT_CONFIG };
  }

  return supervise({
    binary: binaries[provider], args, env: accountEnv(env, account), signals, log, graceMs, pollMs,
    label: `work account ${id}`, provider,
    check: async () => {
      const current = await findAccount(file, id, provider);
      if (current.token !== account.token) throw new Error("its token was replaced; start a new conversation");
    },
  });
}

/** Both native launchers supervise the child group until the projection changes. */
export async function supervise({ binary, args, env, signals, log, graceMs, pollMs, label, provider, check }) {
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
  let pollTimer = null, killTimer = null, revoked = false, exited = false;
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
  // One read at a time; the next is scheduled only after this one settles.
  const poll = async () => {
    pollTimer = null;
    try { await check(); } catch (error) {
      stop(error.message);
      return;
    }
    if (!exited && !revoked) pollTimer = setTimeout(poll, pollMs);
  };
  pollTimer = setTimeout(poll, pollMs);

  return await new Promise((resolve) => {
    const finish = (result) => {
      if (exited) return;
      exited = true;
      clearTimeout(pollTimer);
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
