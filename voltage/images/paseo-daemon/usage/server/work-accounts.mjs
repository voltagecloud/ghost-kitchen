// The owner's hosted work accounts: the manager writes them to the daemon
// Secret key BUZZ_PASEO_WORK_ACCOUNTS, which Terraform mounts as
// work-accounts.json in the credentials directory. One Paseo provider runs
// each account through work-account-launch.mjs.
//
// This file lives in the usage plugin because a Paseo plugin bundle cannot
// import files outside its directory. The image also installs it at
// /usr/local/lib/paseo-buzz/usage/server/work-accounts.mjs for the
// entrypoint, the reload hook, the agent watcher, and the launcher.
//
// Tokens never appear in an error message, a log line, a provider entry, or
// config.json. Callers keep them in memory only.
import { constants, promises as fs } from "node:fs";
import path from "node:path";

/** Largest accepted file. The manager writes at most 32 short entries. */
export const MAX_WORK_ACCOUNTS_BYTES = 64 * 1024;
/** Most accounts the file may list. */
export const MAX_WORK_ACCOUNTS = 32;
/** Longest alias, in code points. */
export const MAX_ALIAS_CHARS = 48;
/** A credential as the buzz-agent profile accepts it. */
const MAX_TOKEN_CHARS = 8192;
/** The manager's account id. */
export const ACCOUNT_ID = /^wa_[a-z2-7]{26}$/;
/**
 * The Paseo provider id of an account. This exact pattern is reserved: no
 * Buzz agent may take it, and reload replaces every provider that has it.
 */
export const WORK_ACCOUNT_PROVIDER_ID = /^wa-[a-z2-7]{26}$/;
/** Where Terraform mounts the file when PASEO_CREDENTIALS_DIR is not set. */
export const DEFAULT_CREDENTIALS_DIR = "/etc/paseo-buzz/credentials";
export const WORK_ACCOUNTS_FILE_NAME = "work-accounts.json";
/** The launch command of every account provider: NODE LAUNCHER <id> <provider>. */
export const NODE = "/usr/local/bin/node";
export const LAUNCHER = "/usr/local/lib/paseo-buzz/work-account-launch.mjs";
/** The shared ChatGPT profile launcher and its fixed mounted grant file. */
export const SHARED_LAUNCHER = "/usr/local/lib/paseo-buzz/shared-login.mjs";
export const SHARED_GRANT = `${DEFAULT_CREDENTIALS_DIR}/codex-login.json`;

const TOKEN_PREFIX = Object.freeze({ claude: "sk-ant-oat01-", codex: "at-" });
export const WORK_ACCOUNT_PROVIDERS = Object.freeze(Object.keys(TOKEN_PREFIX));
const BRAND = Object.freeze({ claude: "Claude", codex: "ChatGPT" });
const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const exactKeys = (value, keys) => Object.keys(value).length === keys.length && keys.every((key) => Object.hasOwn(value, key));

/** The Paseo provider id of account `id` (`wa_…` becomes `wa-…`). */
export const providerIdFor = (id) => `wa-${id.slice(3)}`;
/** Whether `id` is a provider id this image manages for a work account. */
export const isWorkAccountProviderId = (id) => typeof id === "string" && WORK_ACCOUNT_PROVIDER_ID.test(id);

/**
 * The accounts file: BUZZ_PASEO_WORK_ACCOUNTS_FILE (tests), else
 * work-accounts.json in PASEO_CREDENTIALS_DIR, else in the image's
 * root-owned credentials directory. Never the writable home.
 */
export function workAccountsFile(env = process.env) {
  if (env.BUZZ_PASEO_WORK_ACCOUNTS_FILE) return env.BUZZ_PASEO_WORK_ACCOUNTS_FILE;
  return path.join(env.PASEO_CREDENTIALS_DIR || DEFAULT_CREDENTIALS_DIR, WORK_ACCOUNTS_FILE_NAME);
}

/**
 * Parse and validate the file's text. Returns `[{id, provider, alias, token}]`
 * in file order. Throws an Error that names the first invalid field, never
 * its value; the caller then treats the whole file as invalid.
 */
export function parseWorkAccounts(text) {
  if (typeof text !== "string" || Buffer.byteLength(text) > MAX_WORK_ACCOUNTS_BYTES) {
    throw new Error(`the work accounts file exceeds ${MAX_WORK_ACCOUNTS_BYTES} bytes`);
  }
  let data;
  // JSON.parse messages can quote the input; never pass them on.
  try { data = JSON.parse(text); } catch { throw new Error("the work accounts file is not valid JSON"); }
  if (!record(data) || !exactKeys(data, ["version", "accounts"])) {
    throw new Error("the work accounts file must be an object with only version and accounts");
  }
  if (data.version !== 1) throw new Error("the work accounts file has an unsupported version");
  if (!Array.isArray(data.accounts) || data.accounts.length > MAX_WORK_ACCOUNTS) {
    throw new Error(`accounts must be an array of at most ${MAX_WORK_ACCOUNTS} entries`);
  }
  const ids = new Set();
  return data.accounts.map((account, index) => {
    const where = `accounts[${index}]`;
    if (!record(account) || !exactKeys(account, ["id", "provider", "alias", "token"])) {
      throw new Error(`${where} must have only id, provider, alias and token`);
    }
    const { id, provider, alias, token } = account;
    if (typeof id !== "string" || !ACCOUNT_ID.test(id)) throw new Error(`${where}.id is invalid`);
    if (ids.has(id)) throw new Error(`${where}.id is duplicated`);
    ids.add(id);
    if (!Object.hasOwn(TOKEN_PREFIX, provider)) throw new Error(`${where}.provider is not supported`);
    const length = typeof alias === "string" ? [...alias].length : 0;
    if (length < 1 || length > MAX_ALIAS_CHARS) throw new Error(`${where}.alias must have 1 to ${MAX_ALIAS_CHARS} characters`);
    if (typeof token !== "string" || !token.startsWith(TOKEN_PREFIX[provider]) ||
        token.length <= TOKEN_PREFIX[provider].length || token.length > MAX_TOKEN_CHARS || /[\s\p{Cc}]/u.test(token)) {
      throw new Error(`${where}.token is not a valid ${BRAND[provider]} token`);
    }
    return { id, provider, alias, token };
  });
}

/** Read at most `limit + 1` bytes of a regular file; null when it does not exist. */
export async function readBounded(file, limit) {
  let handle;
  try {
    // O_NONBLOCK: a FIFO in place of the file cannot block the reader.
    handle = await fs.open(file, constants.O_RDONLY | constants.O_NONBLOCK);
  } catch (error) {
    if (error.code === "ENOENT") return null;
    throw new Error(`the work accounts file could not be opened (${error.code ?? "error"})`);
  }
  try {
    if (!(await handle.stat()).isFile()) throw new Error("the work accounts file is not a regular file");
    const buffer = Buffer.alloc(limit + 1);
    let length = 0;
    for (;;) {
      const { bytesRead } = await handle.read(buffer, length, buffer.length - length, null);
      if (bytesRead === 0) break;
      length += bytesRead;
      if (length > limit) throw new Error(`the work accounts file exceeds ${limit} bytes`);
    }
    return buffer.subarray(0, length).toString("utf8");
  } finally {
    await handle.close();
  }
}

/**
 * The validated accounts in `file`; `[]` when the file does not exist (the
 * owner has none). Throws when it cannot be read or is invalid. `read`
 * replaces the bounded file read, for callers that inject file access.
 */
export async function readWorkAccounts(file, { read } = {}) {
  let text;
  if (read) {
    try { text = await read(file, "utf8"); } catch (error) {
      if (error.code === "ENOENT") return [];
      throw new Error(`the work accounts file could not be read (${error.code ?? "error"})`);
    }
  } else {
    text = await readBounded(file, MAX_WORK_ACCOUNTS_BYTES);
    if (text === null) return [];
  }
  return parseWorkAccounts(text);
}

/**
 * An alias for display. Aliases are untrusted: whitespace runs become one
 * space; control, format (including bidi) and unpaired surrogate characters
 * are removed; the length is capped. Empty results use a short id fallback.
 */
export function displayAlias(alias, id) {
  const text = String(alias ?? "").replace(/\s+/g, " ").replace(/[\p{Cc}\p{Cf}\p{Cs}]/gu, "").replace(/ {2,}/g, " ").trim();
  const chars = [...text].slice(0, MAX_ALIAS_CHARS);
  return chars.length ? chars.join("").trimEnd() : `account ${String(id ?? "").slice(3, 9)}`;
}

/** The provider label: `Personal assistant (Claude · <alias>)`. */
export function workAccountLabel(account) {
  return `Personal assistant (${BRAND[account.provider]} · ${displayAlias(account.alias, account.id)})`;
}

/**
 * The account id that `launch` runs, when it is exactly the account
 * launcher for `provider`; otherwise null. Paseo reports the provider's
 * configured `command` as the usage launch.
 */
export function launchedAccount(launch, provider) {
  const args = launch?.args;
  if (launch?.command !== NODE || !Array.isArray(args) || args.length !== 3) return null;
  const [launcher, id, kind] = args;
  return launcher === LAUNCHER && typeof id === "string" && ACCOUNT_ID.test(id) && kind === provider ? id : null;
}

/** Whether `launch` is the shared ChatGPT profile launcher, unchanged. */
export function isSharedCodexLaunch(launch) {
  return launch?.command === NODE && Array.isArray(launch?.args) &&
    launch.args.length === 1 && launch.args[0] === SHARED_LAUNCHER;
}
