import { execFile } from "node:child_process";
import { constants } from "node:fs";
import { access, lstat, mkdir, readFile, stat, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { delimiter, isAbsolute, join } from "node:path";
import { promisify } from "node:util";
import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import { accountName, addWorkAccount, prepareWorkAccount, workAccounts } from "../shared/work-accounts";

const adapters = {
  codex: { label: "Codex", home: "CODEX_HOME", login: "login",
    endpoints: {},
    overrides: ["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN", "CODEX_CONFIG", "OPENAI_BASE_URL"] },
  claude: { label: "Claude Code", home: "CLAUDE_CONFIG_DIR", login: "auth login",
    endpoints: { ANTHROPIC_BASE_URL: "https://api.anthropic.com" },
    overrides: ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_BASE_URL",
      "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY",
      "CLAUDE_CODE_USE_MANTLE", "CLAUDE_CODE_USE_ANTHROPIC_AWS", "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "ANTHROPIC_PROFILE",
      "ANTHROPIC_FEDERATION_CONFIG", "ANTHROPIC_FEDERATION_PROFILE"] },
} as const;
type Provider = keyof typeof adapters;
const run = promisify(execFile);
const accountsDirectory = () => join(process.env.XDG_DATA_HOME || join(homedir(), ".local", "share"), "buzz-accounts");
const local = () => process.platform !== "win32" && !process.env.BUZZ_PASEO_OWNER && !process.env.BUZZ_AUTH_TAG;
const profilePath = (provider: Provider, name: string) => join(accountsDirectory(), `${provider}-${name}`);
const shellValue = (value: string) => `'${value.replaceAll("'", "'\\''")}'`;

async function nativeExecutable(provider: Provider) {
  for (const directory of (process.env.PATH ?? "").split(delimiter).filter(isAbsolute)) {
    const candidate = join(directory, provider);
    if (!(await stat(candidate).catch(() => null))?.isFile()) continue;
    if (await access(candidate, constants.X_OK).then(() => true, () => false)) return candidate;
  }
  throw new Error("Install the provider's native CLI on this workstation.");
}

async function privateDirectory(path: string, create = false) {
  if (create) await mkdir(path, { recursive: true, mode: 0o700 });
  if (!(await lstat(path)).isDirectory()) throw new Error("Use a separate local directory for each work account.");
}

const codexAuth = z.object({ auth_mode: z.literal("chatgpt"), tokens: z.object({
  account_id: z.uuid(), id_token: z.string(), access_token: z.string(),
}) });
const codexClaims = z.object({ "https://api.openai.com/auth": z.object({ chatgpt_account_id: z.uuid() }) });
const claimsOf = (token: string) => JSON.parse(Buffer.from(token.split(".")[1] ?? "", "base64url").toString("utf8"));
/**
 * The ChatGPT workspace of a subscription login. Any workspace or personal
 * plan is accepted; the tokens must agree so the profile pins one workspace.
 */
async function codexWorkspace(path: string) {
  const { tokens } = codexAuth.parse(JSON.parse(await readFile(join(path, "auth.json"), "utf8")));
  for (const token of [tokens.id_token, tokens.access_token])
    if (codexClaims.parse(claimsOf(token))["https://api.openai.com/auth"].chatgpt_account_id !== tokens.account_id)
      throw new Error("The login tokens name different ChatGPT workspaces.");
  return tokens.account_id;
}

/** The organization of a claude.ai subscription login, if Claude Code reports one. */
async function claudeOrganization(path: string, executable: string) {
  const env = { ...process.env, CLAUDE_CONFIG_DIR: path };
  for (const key of adapters.claude.overrides) delete (env as NodeJS.ProcessEnv)[key];
  const { stdout } = await run(executable, ["auth", "status"], { env, timeout: 8_000, maxBuffer: 32_768 });
  // A personal Pro or Max login can report no org, or `"orgId": null`.
  return z.object({ loggedIn: z.literal(true), authMethod: z.literal("claude.ai"), orgId: z.uuid().nullish() })
    .parse(JSON.parse(stdout)).orgId ?? undefined;
}

/**
 * Check that the profile holds a subscription login, never an API key, and
 * return the org the provider reports. The org is display information only:
 * any account the owner connects is accepted.
 */
async function workIdentity(provider: Provider, path: string, executable: string): Promise<string | undefined> {
  await privateDirectory(path);
  return provider === "codex" ? codexWorkspace(path) : claudeOrganization(path, executable);
}

const verifiedFile = "buzz-work-account.json";
const verifiedRecord = z.object({ provider: z.enum(["codex", "claude"]), org: z.uuid().optional(), verified_at: z.number().int() }).strict();
/** The org the provider reported for a profile when it was added, for display. */
async function verifiedOrg(provider: Provider, path: string) {
  const record = verifiedRecord.safeParse(JSON.parse(await readFile(join(path, verifiedFile), "utf8").catch(() => "null")));
  return record.success && record.data.provider === provider ? record.data.org : undefined;
}

/**
 * Restrict a Codex profile to ChatGPT login. With `workspace`, also pin the
 * profile to the workspace it signed in to, so a later login cannot move it.
 */
async function prepareCodex(path: string, workspace?: string) {
  const file = join(path, "config.toml");
  const settings = `cli_auth_credentials_store = "file"\nforced_login_method = "chatgpt"\n`;
  try { await writeFile(file, settings, { flag: "wx", mode: 0o600 }); }
  catch (error) { if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error; }
  // The helper owns only the two top-level login settings.
  const text = await readFile(file, "utf8");
  const top = text.split(/^\s*\[/m, 1)[0];
  if (!/^\s*forced_login_method\s*=\s*"chatgpt"\s*(?:#.*)?$/m.test(top))
    throw new Error("This Codex profile needs ChatGPT login.");
  if (/^\s*(?:model_provider|chatgpt_base_url|openai_base_url)\s*=/m.test(top))
    throw new Error("Use a native Codex profile without an endpoint or provider override.");
  const pinned = top.split("\n").map(line => line.replace(/\s*#.*$/, "").trim().match(/^forced_chatgpt_workspace_id\s*=\s*"([\da-f-]+)"$/)?.[1]).filter(Boolean);
  if (!workspace) return;
  if (pinned.length > 1 || (pinned.length === 1 && pinned[0] !== workspace))
    throw new Error("This Codex profile is pinned to another workspace.");
  // Top-level keys go before the first table.
  if (!pinned.length) await writeFile(file, `forced_chatgpt_workspace_id = "${workspace}"\n${text}`, { mode: 0o600 });
}

export function registerWorkAccounts(server: PluginServerContext) {
  server.handle(workAccounts, async (_, { paseo }) => {
    if (!local()) return { local: false, routes: [] };
    const { config: { providers } } = await paseo.config.get();
    const routes = Object.entries(providers).flatMap(([id, entry]) => {
      const provider = entry.extends;
      if (provider !== "codex" && provider !== "claude") return [];
      const name = id.slice(provider.length + 1);
      if (id !== `${provider}-${name}` || !accountName.safeParse(name).success ||
          (entry.env as Record<string, string> | undefined)?.[adapters[provider].home] !== profilePath(provider, name)) return [];
      return [{ id, label: typeof entry.label === "string" ? entry.label : id, provider, name }];
    });
    const withOrg = await Promise.all(routes.map(async ({ name, ...route }) => {
      const org = await verifiedOrg(route.provider, profilePath(route.provider, name));
      return org ? { ...route, org } : route;
    }));
    return { local: true, routes: withOrg.sort((a, b) => a.id.localeCompare(b.id)) };
  });

  server.handle(prepareWorkAccount, async ({ provider, name }) => {
    if (!local()) throw new Error("Choose your personal Paseo host to connect a work login.");
    const adapter = adapters[provider];
    const path = profilePath(provider, name);
    try {
      const executable = await nativeExecutable(provider);
      await privateDirectory(path, true);
      if (provider === "codex") await prepareCodex(path);
      const clean = adapter.overrides.map(key => `-u ${key}`).join(" ");
      return { command: `env ${clean} ${adapter.home}=${shellValue(path)} ${shellValue(executable)} ${adapter.login}` };
    } catch {
      throw new Error("Could not prepare this account. Install the provider CLI and choose a separate profile for the new account.");
    }
  });

  server.handle(addWorkAccount, async ({ provider, name }, { paseo }) => {
    if (!local()) throw new Error("Choose your personal Paseo host to connect a work login.");
    const adapter = adapters[provider];
    const path = profilePath(provider, name);
    const executable = await nativeExecutable(provider);
    let org: string | undefined;
    try {
      org = await workIdentity(provider, path, executable);
      if (provider === "codex") await prepareCodex(path, org);
    } catch {
      throw new Error("Finish signing in with the provider's subscription login, then check the account again.");
    }
    const id = `${provider}-${name}`;
    const { config: { providers } } = await paseo.config.get();
    const current = providers[id];
    const env = { [adapter.home]: path, ...Object.fromEntries(adapter.overrides.map(key => [key, ""])), ...adapter.endpoints };
    const currentEnv = current?.env as Record<string, string> | undefined;
    const currentCommand = current?.command;
    const compatibleCommand = currentCommand === undefined || (Array.isArray(currentCommand) && currentCommand.length === 1 &&
      (currentCommand[0] === provider || currentCommand[0] === executable));
    if (current && (current.extends !== provider || currentEnv?.[adapter.home] !== path ||
        !compatibleCommand ||
        Object.entries(env).some(([key, value]) => key !== adapter.home && currentEnv?.[key] && currentEnv[key] !== value)))
      throw new Error("A different route already uses this name.");
    const label = typeof current?.label === "string" ? current.label : `${adapter.label} (${name})`;
    // A derived Paseo provider inherits its base launch settings. Write the
    // native command and every credential selector at the alias layer.
    // Record the reported org for display. It never gates a launch.
    await writeFile(join(path, verifiedFile), JSON.stringify({ provider, ...(org && { org }), verified_at: Math.floor(Date.now() / 1000) }), { mode: 0o600 });
    await paseo.config.patch({ providers: { [id]: { extends: provider, label, command: [executable], env: { ...currentEnv, ...env } } } });
    return org ? { id, label, provider, org } : { id, label, provider };
  });
}
