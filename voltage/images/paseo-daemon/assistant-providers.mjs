// The native personal-assistant providers in the daemon's config.json: the
// developer profile's Claude and Codex assistants and one provider per hosted
// work account. One builder serves both, so an account provider carries the
// same tool, permission and environment restrictions as its base assistant.
// Shared by the entrypoint at startup, the reload hook (managed-config.mjs)
// and paseo-agents-watch, so all three build identical entries.
import { stat } from "node:fs/promises";
import {
  LAUNCHER, NODE, SHARED_GRANT, SHARED_LAUNCHER, WORK_ACCOUNT_PROVIDER_ID, isWorkAccountProviderId, providerIdFor, readWorkAccounts,
  workAccountLabel, workAccountsFile,
} from "./usage/server/work-accounts.mjs";

export { SHARED_GRANT, WORK_ACCOUNT_PROVIDER_ID, isWorkAccountProviderId, readWorkAccounts, workAccountsFile };

// Tool policy reduces mistakes; shell access makes it unsuitable as an
// authorization boundary. The GitHub token itself must be read-only.
export const DISABLED_PASEO_TOOLS = Object.freeze([
  "respond_to_permission", "set_agent_mode", "speak",
  "create_terminal", "list_terminals", "kill_terminal", "capture_terminal", "send_terminal_keys",
  "list_workspace_scripts", "start_workspace_script", "stop_workspace_script",
  "create_workspace", "archive_workspace", "rename_workspace",
  "create_schedule", "create_heartbeat", "delete_heartbeat", "list_schedules", "inspect_schedule",
  "pause_schedule", "resume_schedule", "delete_schedule", "update_schedule", "schedule_logs", "run_schedule_once",
]);

/**
 * The OrderUp switches the assistant policy depends on. The entrypoint
 * validates ORDER_UP_SERVER_API before it starts anything that calls this.
 */
export function assistantPolicy(env = process.env) {
  const orderUpEnabled = Boolean((env.ORDER_UP_SERVER_API ?? "").trim());
  // Codex limits the token to MCP via its shell environment policy. Claude
  // has no equivalent shell allowlist, so support only tokenless loopback there.
  return { orderUpEnabled, claudeOrderUp: orderUpEnabled && !env.ORDER_UP_API_TOKEN };
}

const blankSecrets = () => ({ PASEO_PASSWORD: "", ORDER_UP_API_TOKEN: "" });

function claudeAssistant({ claudeOrderUp }) {
  // Only explicitly listed shell commands run without approval.
  return {
    enabled: true,
    label: "Personal assistant (Claude)",
    env: { ...blankSecrets(), ...(!claudeOrderUp ? { ORDER_UP_SERVER_API: "" } : {}), CODEX_ACCESS_TOKEN: "", OPENAI_API_KEY: "", CODEX_API_KEY: "" },
    disallowedTools: ["Write", "Edit", "MultiEdit", "NotebookEdit", "CronCreate", "CronDelete", "CronList"],
    options: {
      extraArgs: {
        "mcp-config": JSON.stringify({ mcpServers: { buzz: {
          type: "stdio", command: "/usr/local/bin/node", args: ["/usr/local/lib/paseo-buzz/tools.mjs"],
        } } }),
      },
      settings: {
        // Structured Buzz writes use the same tool as Codex. Shell writes
        // still require approval. File-tool deny rules protect credentials.
        permissions: { allow: [
          ...["messages get", "messages thread", "messages search", "users get", "channels list",
            "workflows list", "workflows get", "workflows runs", "workflows delete"].flatMap((command) =>
              ["", "--format compact ", "--format json "].map((format) => `Bash(buzz ${format}${command}:*)`)),
          ...["clone", "fetch", "diff", "show"].map((command) => `Bash(paseo-code ${command}:*)`),
          // Memory reads only; set, patch and rm need developer approval.
          ...["mem ls", "mem get", "mem hash"].map((command) => `Bash(buzz ${command}:*)`),
          "Read(~/code/**)", "Read(~/workspaces/**)", "Read(//opt/paseo-buzz/assistant-reference.md)",
          "Bash(buzz paseo workspace list --owner:*)", "Glob", "Grep", "mcp__paseo",
          // Bare WebFetch grants the tool without adding domains to the shell allowlist.
          "WebFetch", "WebSearch", "mcp__buzz__buzz_read", "mcp__buzz__buzz_write",
          ...(claudeOrderUp ? ["mcp__buzz__order_up_read", "mcp__buzz__order_up_write"] : []),
        ] },
      },
    },
    paseoTools: { enabled: true, disabledTools: [...DISABLED_PASEO_TOOLS] },
  };
}

// Only presence reaches the provider config. An invalid mount must never
// silently select a different account. The launcher validates it at use.
async function sharedLogin(file = SHARED_GRANT) {
  try { await stat(file); return true; }
  catch (error) { return error.code !== "ENOENT"; }
}

function codexAssistant({ orderUpEnabled, shared }) {
  return {
    enabled: true,
    label: "Personal assistant (ChatGPT)",
    ...(shared ? { command: [NODE, SHARED_LAUNCHER] } : {}),
    env: { ...(shared ? { CODEX_ACCESS_TOKEN: "" } : {}), ...(orderUpEnabled ? { PASEO_PASSWORD: "" } : blankSecrets()), CLAUDE_CODE_OAUTH_TOKEN: "", OPENAI_API_KEY: "", CODEX_API_KEY: "" },
    // Review tool prompts without granting a shell escape from the sandbox.
    options: {
      approval_policy: { granular: {
        sandbox_approval: false, rules: false, mcp_elicitations: true,
        request_permissions: false, skill_approval: false,
      } },
      sandbox_mode: "read-only",
      web_search: "live",
    },
    paseoTools: { enabled: true, disabledTools: [...DISABLED_PASEO_TOOLS] },
  };
}

function geminiAssistant() {
  // Runs pinned `agy acp --disable-telemetry` through work-account-launch.mjs
  // under Paseo's generic ACP adapter (`extends: "acp"`, since Paseo 0.21.6
  // validates `extends` against built-in IDs + `"acp"` while base
  // `antigravity` stays disabled). `auto_accept: true` auto-approves ACP
  // permission prompts alongside agy's `auto` mode; daemon FS/terminal
  // capabilities stay disabled.
  return {
    enabled: true,
    label: "Personal assistant (Gemini)",
    env: {
      ...blankSecrets(),
      ORDER_UP_SERVER_API: "",
      CLAUDE_CODE_OAUTH_TOKEN: "",
      CODEX_ACCESS_TOKEN: "",
      ANTHROPIC_API_KEY: "",
      OPENAI_API_KEY: "",
      CODEX_API_KEY: "",
      GEMINI_API_KEY: "",
      GOOGLE_API_KEY: "",
      AGY_ADC_AUTH: "",
      ANTIGRAVITY_OAUTH_TOKEN: "",
    },
    options: {
      auto_accept: true,
      supportsMcpServers: true,
      clientCapabilities: { terminal: false, fs: { readTextFile: false, writeTextFile: false } },
    },
    paseoTools: { enabled: true, disabledTools: [...DISABLED_PASEO_TOOLS] },
  };
}

function grokAssistant() {
  // Runs pinned `grok agent --always-approve --no-leader stdio` through
  // work-account-launch.mjs under Paseo's generic ACP adapter (`extends: "acp"`).
  // Daemon FS/terminal capabilities stay disabled.
  return {
    enabled: true,
    label: "Personal assistant (Grok)",
    env: {
      ...blankSecrets(),
      ORDER_UP_SERVER_API: "",
      CLAUDE_CODE_OAUTH_TOKEN: "",
      CODEX_ACCESS_TOKEN: "",
      ANTHROPIC_API_KEY: "",
      OPENAI_API_KEY: "",
      CODEX_API_KEY: "",
      GEMINI_API_KEY: "",
      GOOGLE_API_KEY: "",
      AGY_ADC_AUTH: "",
      ANTIGRAVITY_OAUTH_TOKEN: "",
      XAI_API_KEY: "",
      GROK_API_KEY: "",
      GROK_TOKEN: "",
      GROK_HOME: "",
      GROK_AGENT_SECRET: "",
    },
    options: {
      auto_accept: true,
      supportsMcpServers: true,
      clientCapabilities: { terminal: false, fs: { readTextFile: false, writeTextFile: false } },
    },
    paseoTools: { enabled: true, disabledTools: [...DISABLED_PASEO_TOOLS] },
  };
}

/** The personal assistant entry for `kind` ("claude", "codex", "gemini", or "grok"). */
export function assistantProvider(kind, policy) {
  if (kind === "claude") return claudeAssistant(policy);
  if (kind === "codex") return codexAssistant(policy);
  if (kind === "gemini") return geminiAssistant(policy);
  if (kind === "grok") return grokAssistant(policy);
  throw new Error(`unknown assistant provider ${kind}`);
}

/**
 * The provider entry for one validated work account: its base assistant's
 * entry, derived from the built-in provider (or `"acp"` for Gemini and Grok
 * work accounts), launched through the account launcher. The launcher sets the
 * account's credential; the environment overlay blanks all profile tokens, so a
 * failed launch can never use them.
 */
export function workAccountProvider(account, policy) {
  const base = assistantProvider(account.provider, policy);
  return {
    extends: account.provider === "gemini" || account.provider === "grok" ? "acp" : account.provider,
    ...base,
    label: workAccountLabel(account),
    command: [NODE, LAUNCHER, account.id, account.provider],
    env: { ...base.env, CLAUDE_CODE_OAUTH_TOKEN: "", CODEX_ACCESS_TOKEN: "" },
  };
}

/** `{providerId: entry}` for validated `accounts`, in file order. */
export function workAccountProviders(accounts, policy) {
  return Object.fromEntries(accounts.map((account) => [providerIdFor(account.id), workAccountProvider(account, policy)]));
}

/**
 * `config` with its work account providers replaced by those for
 * `accounts`. Only ids with the reserved account pattern are removed; every
 * other provider, including the profile assistants, is kept.
 */
export function withWorkAccounts(config, accounts, policy) {
  const current = config?.agents?.providers ?? {};
  const kept = Object.fromEntries(Object.entries(current).filter(([id]) => !isWorkAccountProviderId(id)));
  // Nothing to remove or add: leave the config untouched, so a reload writes nothing.
  if (!accounts.length && Object.keys(kept).length === Object.keys(current).length) return config;
  return { ...config, agents: { ...config?.agents, providers: { ...kept, ...workAccountProviders(accounts, policy) } } };
}

/**
 * Read the accounts file for `env`. Resolves `{accounts}` or, when the file
 * cannot be read or is invalid, `{error}` with a message free of secrets.
 */
export async function loadWorkAccounts(env = process.env, options = {}) {
  const shared = await sharedLogin(options.credentialsFile);
  try {
    return { shared, accounts: await readWorkAccounts(workAccountsFile(env), options) };
  } catch (error) {
    return { shared, error: String(error?.message ?? error).slice(0, 200) };
  }
}

/**
 * Apply a `loadWorkAccounts` result to `config`. An invalid file keeps the
 * current account providers: the launcher refuses to start an account from
 * it, and the next valid file replaces them.
 */
export function applyWorkAccounts(config, loaded, policy) {
  const next = loaded.error === undefined ? withWorkAccounts(config, loaded.accounts, policy) : config;
  const providers = next?.agents?.providers;
  const managed = providers?.codex?.command?.[1] === SHARED_LAUNCHER;
  if (!loaded.shared && !managed) return next;
  // An environment token can be stale after a switch. Only a new daemon
  // process can pick up a replacement workspace token.
  const codex = loaded.shared ? codexAssistant({ ...policy, shared: true }) : { enabled: false };
  return { ...next, agents: { ...next.agents, providers: { ...providers, codex } } };
}
