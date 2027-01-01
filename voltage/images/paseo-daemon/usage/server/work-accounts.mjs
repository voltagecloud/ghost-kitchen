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

/** Largest accepted file. Up to 32 entries including PEM certs and OAuth JSON. */
export const MAX_WORK_ACCOUNTS_BYTES = 256 * 1024;
/** Most accounts the file may list. */
export const MAX_WORK_ACCOUNTS = 32;
/** Longest alias, in code points. */
export const MAX_ALIAS_CHARS = 48;
/** A credential as the buzz-agent profile accepts it. */
const MAX_TOKEN_CHARS = 8192;
/** The manager's account id. */
export const ACCOUNT_ID = /^wa_[a-z2-7]{26}$/;
/** Work-account Codex broker refresh grant seed. */
export const BROKER_REFRESH_TOKEN = /^wa_[a-z2-7]{26}\.[a-f0-9]{32}\.seed$/;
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
export const WORK_ACCOUNT_PROVIDERS = Object.freeze(["claude", "codex", "gemini", "grok"]);
const BRAND = Object.freeze({ claude: "Claude", codex: "ChatGPT", gemini: "Gemini", grok: "Grok" });
const GEMINI_EMAIL = /^[^@\s\p{Cc}]+@voltage\.cloud$/u;
const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const exactKeys = (value, keys) => Object.keys(value).length === keys.length && keys.every((key) => Object.hasOwn(value, key));

/** Validate a Codex broker grant `{url, ca_certificate, refresh_token}`. */
export function isValidCodexGrant(grant, { accountId } = {}) {
  if (!record(grant) || !exactKeys(grant, ["url", "ca_certificate", "refresh_token"])) return false;
  if (typeof grant.url !== "string") return false;
  let url;
  try { url = new URL(grant.url); } catch { return false; }
  if (url.protocol !== "https:" || url.pathname !== "/oauth/token" ||
      url.username || url.password || url.search || url.hash) {
    return false;
  }
  if (typeof grant.ca_certificate !== "string" || grant.ca_certificate.length > MAX_TOKEN_CHARS ||
      !grant.ca_certificate.startsWith("-----BEGIN CERTIFICATE-----\n")) {
    return false;
  }
  if (typeof grant.refresh_token !== "string" || grant.refresh_token.length > MAX_TOKEN_CHARS) return false;
  if (accountId !== undefined) {
    return BROKER_REFRESH_TOKEN.test(grant.refresh_token) && grant.refresh_token.startsWith(`${accountId}.`);
  }
  return /^[^.\s]+\.[a-f0-9]{32}\.seed$/.test(grant.refresh_token);
}

/**
 * Validate and decode a base64-encoded Gemini (`agy`) sign-in payload.
 * Returns the UTF-8 JSON text on success, or null when invalid.
 */
export function decodeGeminiLogin(login) {
  if (typeof login !== "string" || !login.length || login.length > MAX_TOKEN_CHARS || /[\s\p{Cc}]/u.test(login)) {
    return null;
  }
  const raw = Buffer.from(login, "base64");
  if (!raw.length || raw.length > MAX_TOKEN_CHARS || raw.toString("base64") !== login) return null;
  const text = raw.toString("utf8");
  let saved;
  try { saved = JSON.parse(text); } catch { return null; }
  if (!record(saved) || saved.auth_method !== "consumer" ||
      !record(saved.token) || Object.keys(saved.token).length === 0 ||
      typeof saved.id_token_email !== "string" || !GEMINI_EMAIL.test(saved.id_token_email)) {
    return null;
  }
  return text;
}

/** Maximum decoded UTF-8 JSON bytes for a Grok Build CLI `auth.json` login. */
const MAX_GROK_RAW_BYTES = 6144;
const UTF8_STRICT = new TextDecoder("utf-8", { fatal: true });

/**
 * Validate and decode a base64-encoded Grok Build CLI (`auth.json`) sign-in
 * payload. Returns the UTF-8 JSON text on success, or null when invalid.
 */
export function decodeGrokLogin(login) {
  if (typeof login !== "string" || !login.length || login.length > MAX_TOKEN_CHARS || /[\s\p{Cc}]/u.test(login)) {
    return null;
  }
  const raw = Buffer.from(login, "base64");
  if (!raw.length || raw.length > MAX_GROK_RAW_BYTES || raw.toString("base64") !== login) return null;
  let text;
  try { text = UTF8_STRICT.decode(raw); } catch { return null; }
  let saved;
  try { saved = JSON.parse(text); } catch { return null; }
  if (!record(saved) || Object.keys(saved).length === 0) return null;
  const hasTopLevelToken = typeof saved.access_token === "string" && saved.access_token.trim().length > 0;
  const hasNestedKey = Object.values(saved).some(
    (entry) => record(entry) && typeof entry.key === "string" && entry.key.trim().length > 0,
  );
  if (!hasTopLevelToken && !hasNestedKey) return null;
  return text;
}

/** Compare parsed mounts in memory. Alias changes do not replace a login. */
export function sameWorkAccountCredential(a, b) {
  if (!a || !b || a.id !== b.id || a.provider !== b.provider) return false;
  if (a.provider === "gemini" || a.provider === "grok") return typeof a.login === "string" && a.login === b.login;
  if (a.provider === "codex" && (a.grant || b.grant)) {
    return Boolean(a.grant && b.grant) &&
      a.grant.url === b.grant.url &&
      a.grant.ca_certificate === b.grant.ca_certificate &&
      a.grant.refresh_token === b.grant.refresh_token;
  }
  return typeof a.token === "string" && a.token === b.token;
}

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
 * Parse and validate the file's text (v1 or v2). Returns validated entries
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
  if (data.version !== 1 && data.version !== 2) throw new Error("the work accounts file has an unsupported version");
  if (!Array.isArray(data.accounts) || data.accounts.length > MAX_WORK_ACCOUNTS) {
    throw new Error(`accounts must be an array of at most ${MAX_WORK_ACCOUNTS} entries`);
  }
  const ids = new Set();
  const validToken = (provider, token) =>
    typeof token === "string" && token.startsWith(TOKEN_PREFIX[provider]) &&
    token.length > TOKEN_PREFIX[provider].length && token.length <= MAX_TOKEN_CHARS && !/[\s\p{Cc}]/u.test(token);
  return data.accounts.map((account, index) => {
    const where = `accounts[${index}]`;
    if (!record(account)) throw new Error(`${where} must be an object`);
    const { id, provider, alias } = account;
    if (typeof id !== "string" || !ACCOUNT_ID.test(id)) throw new Error(`${where}.id is invalid`);
    if (ids.has(id)) throw new Error(`${where}.id is duplicated`);
    ids.add(id);
    const length = typeof alias === "string" ? [...alias].length : 0;
    if (length < 1 || length > MAX_ALIAS_CHARS) throw new Error(`${where}.alias must have 1 to ${MAX_ALIAS_CHARS} characters`);
    if (data.version === 1) {
      if (!exactKeys(account, ["id", "provider", "alias", "token"])) {
        throw new Error(`${where} must have only id, provider, alias and token`);
      }
      if (!Object.hasOwn(TOKEN_PREFIX, provider)) throw new Error(`${where}.provider is not supported`);
      if (!validToken(provider, account.token)) throw new Error(`${where}.token is not a valid ${BRAND[provider]} token`);
      return { id, provider, alias, token: account.token };
    }
    if (typeof provider !== "string" || !WORK_ACCOUNT_PROVIDERS.includes(provider)) {
      throw new Error(`${where}.provider is not supported`);
    }
    if (provider === "claude") {
      if (!exactKeys(account, ["id", "provider", "alias", "token"])) {
        throw new Error(`${where} must have only id, provider, alias and token`);
      }
      if (!validToken(provider, account.token)) throw new Error(`${where}.token is not a valid ${BRAND[provider]} token`);
      return { id, provider, alias, token: account.token };
    }
    if (provider === "codex") {
      if (Object.hasOwn(account, "grant")) {
        if (!exactKeys(account, ["id", "provider", "alias", "grant"])) {
          throw new Error(`${where} must have only id, provider, alias and grant`);
        }
        if (!isValidCodexGrant(account.grant, { accountId: id })) {
          throw new Error(`${where}.grant is not a valid ChatGPT broker grant`);
        }
        const { url, ca_certificate, refresh_token } = account.grant;
        return { id, provider, alias, grant: { url, ca_certificate, refresh_token } };
      }
      if (!exactKeys(account, ["id", "provider", "alias", "token"])) {
        throw new Error(`${where} must have only id, provider, alias and token or grant`);
      }
      if (!validToken(provider, account.token)) throw new Error(`${where}.token is not a valid ${BRAND[provider]} token`);
      return { id, provider, alias, token: account.token };
    }
    if (!exactKeys(account, ["id", "provider", "alias", "login"])) {
      throw new Error(`${where} must have only id, provider, alias and login`);
    }
    if (provider === "gemini") {
      if (decodeGeminiLogin(account.login) === null) {
        throw new Error(`${where}.login is not a valid Gemini sign-in`);
      }
      return { id, provider, alias, login: account.login };
    }
    if (decodeGrokLogin(account.login) === null) {
      throw new Error(`${where}.login is not a valid Grok sign-in`);
    }
    return { id, provider, alias, login: account.login };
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

// Only identical, nonempty access tokens in the same provider prove a
// shared login. Broker grants and different tokens stay separate.
export function loginGroups(provider, accounts, profile, profileToken) {
  const groups = profile ? [{ profile: true, work: [] }] : [];
  const seen = new Map();
  if (profile && profileToken) seen.set(profileToken, groups[0]);
  for (const entry of accounts.filter(a => a.provider === provider)) {
    let group = entry.token && seen.get(entry.token);
    if (!group) {
      group = { profile: false, work: [] };
      groups.push(group);
      if (entry.token) seen.set(entry.token, group);
    }
    group.work.push(entry);
  }
  return groups;
}

export function loginLabel(group) {
  const labels = group.work.map(a => displayAlias(a.alias, a.id) + " · " + a.id.slice(-6));
  return [group.profile && "Profile", labels.length && "Work · " + labels.join(" / ")].filter(Boolean).join(" + ");
}
