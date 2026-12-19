// Launch only the profile assistant. Work accounts have their own launcher.
// The manager validates the broker endpoint and binds the projected grant
// to this owner. Never forward the grant in arguments, config or diagnostics.
import { spawnSync } from "node:child_process";
import { request } from "node:https";
import { mkdir, mkdtemp, lstat, readFile, rename, rm, symlink, writeFile } from "node:fs/promises";
import { randomUUID } from "node:crypto";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { SHARED_GRANT } from "./assistant-providers.mjs";
import { readBounded } from "./usage/server/work-accounts.mjs";
import { CLEARED_ENV, EXIT_CONFIG, KILL_GRACE_MS, NATIVE_BINARIES, POLL_MS, supervise } from "./work-account-launch.mjs";

function requireValid(ok) {
  if (!ok) throw new Error("Shared login unavailable");
}

function parseGrant(text) {
  const grant = JSON.parse(text);
  const url = new URL(grant.url);
  requireValid(url.protocol === "https:" && url.pathname === "/oauth/token" &&
    !url.username && !url.password && !url.search && !url.hash &&
    typeof grant.ca_certificate === "string" && grant.ca_certificate.startsWith("-----BEGIN CERTIFICATE-----\n") &&
    typeof grant.refresh_token === "string" && /^[^.\s]+\.[a-f0-9]{32}\.seed$/.test(grant.refresh_token));
  return grant;
}

// Match the worker's native refresh contract. No proxy, redirect or ambient
// TLS roots for this request. Bound both wall time and the response body.
export function bootstrap(grant, timeout = 60_000, signal) {
  return new Promise((resolve, reject) => {
    const req = request(grant.url, {
      signal, method: "POST", ca: grant.ca_certificate, agent: false, rejectUnauthorized: true,
      headers: { "content-type": "application/json" },
    }, async (res) => {
      try {
        requireValid(res.statusCode === 200);
        const chunks = [];
        let size = 0;
        for await (const chunk of res) {
          size += chunk.length;
          requireValid(size <= 65536);
          chunks.push(chunk);
        }
        resolve(JSON.parse(Buffer.concat(chunks)));
      } catch {
        res.destroy();
        reject(new Error("Broker response unavailable"));
      }
    });
    const deadline = setTimeout(() => req.destroy(new Error("Broker timeout")), timeout);
    req.once("close", () => clearTimeout(deadline));
    req.once("error", reject);
    req.end(JSON.stringify({
      client_id: "app_EMoamEEZ73f0CkXaXp7hrann", grant_type: "refresh_token", refresh_token: grant.refresh_token,
    }));
  });
}

function checkedTokens(grant, reply) {
  const { id_token, access_token, account_id, refresh_token } = reply;
  for (const value of [id_token, access_token, account_id, refresh_token]) {
    requireValid(typeof value === "string" && value.length > 0 && value.length <= 8192 && !/[\s\p{Cc}]/u.test(value));
  }
  const prefix = grant.refresh_token.slice(0, -4);
  // The grant ID uses compact hex. The manager encodes the rotation
  // version separately as a hyphenated UUID.
  const version = refresh_token.slice(prefix.length);
  requireValid(refresh_token.startsWith(prefix) &&
    /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/.test(version));
  const claims = JSON.parse(Buffer.from(id_token.split(".")[1], "base64url"));
  requireValid(claims["https://api.openai.com/auth"].chatgpt_account_id === account_id);
  return { id_token, access_token, account_id, refresh_token };
}

// Carry only Codex's two top-level picker defaults across private homes.
// Never import endpoints, provider configuration, credentials or tools.
async function picker(file) {
  const config = await readBounded(file, 256 * 1024).catch(() => null);
  if (!config) return "";
  const script = [
    "import json, re, sys, tomllib",
    "config = tomllib.loads(sys.stdin.read())",
    "for key in ('model', 'model_reasoning_effort'):",
    "    value = config.get(key)",
    "    if isinstance(value, str) and re.fullmatch(r'[a-zA-Z0-9_.-]{1,100}', value):",
    "        print(key, '=', json.dumps(value))",
  ].join("\n");
  const result = spawnSync("/usr/bin/python3", ["-I", "-B", "-c", script], {
    input: config, encoding: "utf8", env: {}, timeout: 3000, maxBuffer: 4096,
  });
  return result.status === 0 ? result.stdout : "";
}

async function savePicker(file, home, initial) {
  const selected = await picker(path.join(home, "config.toml"));
  if (!selected || selected === initial) return;
  const temp = file + "." + randomUUID();
  try {
    await writeFile(temp, selected, { flag: "wx", mode: 0o600 });
    await rename(temp, file);
  } finally {
    await rm(temp, { force: true });
  }
}

export async function launch(args, {
  credentialsFile = SHARED_GRANT, env = process.env, binary = NATIVE_BINARIES.codex, exchange = bootstrap,
  root = "/tmp/paseo-codex", pollMs = POLL_MS, graceMs = KILL_GRACE_MS,
  log = (message) => process.stderr.write(message + "\n"),
} = {}) {
  let home;
  const controller = new AbortController();
  const cancel = () => controller.abort();
  const termination = ["SIGTERM", "SIGHUP", "SIGINT", "SIGQUIT"];
  for (const name of termination) process.on(name, cancel);
  try {
    const file = credentialsFile;
    const read = () => readBounded(file, 32 * 1024);
    const original = await read();
    const grant = parseGrant(original);
    const check = async () => {
      try { if (await read() === original) return; } catch { /* fail closed */ }
      throw new Error("login changed or unavailable");
    };
    const tokens = checkedTokens(grant, await exchange(grant, undefined, controller.signal));
    await check();
    controller.signal.throwIfAborted();

    // Never share an auth writer with another launch, even if a previous
    // launcher died. Share conversation directories, never auth files.
    await mkdir(root, { recursive: true, mode: 0o700 });
    const info = await lstat(root);
    requireValid(info.isDirectory() && info.uid === process.getuid() && (info.mode & 0o077) === 0);
    home = await mkdtemp(path.join(root, "session-"));
    for (const name of ["sessions", "archived_sessions"]) {
      const target = path.join(env.HOME, ".codex", name);
      await mkdir(target, { recursive: true, mode: 0o700 });
      await symlink(target, path.join(home, name));
    }
    const write = (name, data) => writeFile(path.join(home, name), data, { flag: "wx", mode: 0o600 });
    const roots = await readFile("/etc/ssl/certs/ca-certificates.crt", "utf8");
    await write("ca.pem", roots + "\n" + grant.ca_certificate);
    const preferences = path.join(env.HOME, ".codex", "shared-picker.toml");
    const initial = await picker(preferences) || await picker(path.join(env.HOME, ".codex", "config.toml"));
    await write("config.toml", initial + 'cli_auth_credentials_store = "file"\n');
    await write("auth.json", JSON.stringify({
      auth_mode: "chatgpt", OPENAI_API_KEY: null, tokens, last_refresh: new Date().toISOString(),
    }));
    const childEnv = { ...env };
    for (const key of CLEARED_ENV) delete childEnv[key];
    childEnv.CODEX_HOME = home;
    childEnv.CODEX_CA_CERTIFICATE = path.join(home, "ca.pem");
    childEnv.CODEX_REFRESH_TOKEN_URL_OVERRIDE = grant.url;
    await check();
    controller.signal.throwIfAborted();
    const result = await supervise({ binary, args, env: childEnv, signals: process, log, graceMs, pollMs,
      label: "shared ChatGPT assistant", file: credentialsFile, provider: "codex", check });
    if (result.code === 0) await savePicker(preferences, home, initial).catch(() => log("Could not save model preferences."));
    return result;
  } catch {
    log("Shared ChatGPT login unavailable. Check enrollment and start a new conversation.");
    return { code: EXIT_CONFIG };
  } finally {
    try {
      if (home) await rm(home, { recursive: true, force: true });
    } finally {
      for (const name of termination) process.off(name, cancel);
    }
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const result = await launch(process.argv.slice(2));
  if (result.signal) process.kill(process.pid, result.signal);
  else process.exitCode = result.code;
}
