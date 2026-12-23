// The Buzz remote-agent providers in the daemon's config.json, built from
// the manager's agent list. Shared by the entrypoint at startup and by
// paseo-agents-watch when the list changes, so both validate identically.
import { WORK_ACCOUNT_PROVIDER_ID } from "./usage/server/work-accounts.mjs";
import { ASSISTANT_PROVIDER } from "./channels/shared/threads.mjs";

export const HEX_PUBKEY = /^[0-9a-f]{64}$/;
export const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
/** At most this many remote providers. */
export const MAX_AGENTS = 64;
/** The provider that joins channel threads; no agent may take this id. */
export const THREADS_ID = "buzz-threads";
const THREADS_LABEL = "Buzz threads";
/** Labels of overrides written before the rename, still recognised. */
const THREADS_LABELS = new Set([THREADS_LABEL, "Buzz channels"]);

/**
 * Daemon secrets the bridge does not use, blanked in its environment.
 * channels/server/provider.mjs `BLANKED_ENV` blanks the same names.
 */
export const BLANKED_ENV = Object.freeze([
  "PASEO_PASSWORD", "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN", "GITHUB_READ_TOKEN", "GH_TOKEN", "github_read_token",
  "ORDER_UP_API_TOKEN", "BUZZ_LIFIC_INTAKE", "BUZZ_LIFIC_KEY_FILE",
]);
/** The one model every bridge entry preselects; the bridge offers no ACP model option. */
export const BRIDGE_MODEL = "buzz";
const blanked = () => Object.fromEntries(BLANKED_ENV.map((name) => [name, ""]));

/** What every Buzz bridge provider shares: no secrets, no daemon tools. */
function bridge(label, args) {
  // buzz acp-bridge gets BUZZ_RELAY_URL and BUZZ_PRIVATE_KEY from the
  // inherited environment, so config.json holds no secrets. The env overlay
  // blanks the secrets that the bridge does not use. The bridge gets no Paseo
  // tools, no MCP servers, no terminals, and no file access from the daemon.
  return {
    extends: "acp",
    label,
    command: ["buzz", "acp-bridge", ...args],
    env: blanked(),
    options: {
      supportsMcpServers: false,
      clientCapabilities: { terminal: false, fs: { readTextFile: false, writeTextFile: false } },
    },
    paseoTools: { enabled: false },
    // One model, preselected: the bridge offers no ACP model choice, so the
    // picker should not ask for one.
    models: [{ id: BRIDGE_MODEL, label, isDefault: true }],
  };
}

/** One Buzz provider entry for `agent`, acting for `owner`. */
function provider({ label, agent: pubkey, channel }, owner) {
  return bridge(label, ["--agent", pubkey, ...(channel === undefined ? [] : ["--channel", channel]), "--owner", owner]);
}

/**
 * The provider that joins any thread of the owner's workspace channels. A
 * session is a thread, a prompt is an ordinary reply, and only the agents
 * the reply mentions are woken (`buzz acp-bridge --threads`).
 *
 * By default config.json holds the whole bridge entry, and a session shows
 * the thread as labelled text. The buzz-channels plugin also registers
 * `buzz-threads` (channels/server/provider.mjs), but the daemon ignores that
 * registration while an `extends` entry exists. With `plugin`
 * (BUZZ_PASEO_PLUGIN_PROVIDERS=1), config.json holds only an override
 * without `extends`, so the plugin's provider runs and its transformer shows
 * the thread view of Decision 9. The override blanks the unused secrets
 * again and keeps Paseo's tools and the model picker out. The flag stays off
 * until the image contract test covers that path.
 */
function threadsProvider(owner, plugin) {
  const entry = bridge(THREADS_LABEL, ["--threads", "--owner", owner]);
  if (!plugin) return entry;
  const { label, env, paseoTools, models } = entry;
  return { label, env, paseoTools, models };
}

/**
 * Whether the buzz-channels plugin owns `buzz-threads`:
 * `BUZZ_PASEO_PLUGIN_PROVIDERS=1`. The image leaves it unset, so config.json
 * keeps the whole bridge entry (see `threadsProvider`).
 */
export const pluginProviders = (env = process.env) => env.BUZZ_PASEO_PLUGIN_PROVIDERS === "1";

/**
 * Validate `agents` and return `{id: provider}`: one provider per agent and,
 * with an owner, the channel-threads provider (`plugin`: see
 * `threadsProvider`). `taken` holds provider ids that are reserved. Throws an
 * Error naming the first invalid field.
 */
export function buzzProviders(agents, owner, taken, plugin = pluginProviders()) {
  if (!Array.isArray(agents) || agents.length > MAX_AGENTS) {
    throw new Error(`BUZZ_PASEO_AGENTS must be a JSON array of at most ${MAX_AGENTS} providers`);
  }
  if (owner && !HEX_PUBKEY.test(owner)) throw new Error("BUZZ_PASEO_OWNER must be a 64-character hex pubkey");
  if (agents.length && !owner) throw new Error("BUZZ_PASEO_OWNER is required with remote providers");
  const providers = {};
  for (const [index, agent] of agents.entries()) {
    const where = `BUZZ_PASEO_AGENTS[${index}]`;
    const { id, label, agent: pubkey, channel } = agent ?? {};
    if (typeof id !== "string" || (!/^[a-z][a-z0-9-]*$/.test(id) && !HEX_PUBKEY.test(id))) throw new Error(`${where}.id must match ^[a-z][a-z0-9-]*$ or be a full hex pubkey`);
    // Work account providers own the exact `wa-` + 26 base32 pattern.
    if (taken.includes(id) || id === THREADS_ID || id === ASSISTANT_PROVIDER || WORK_ACCOUNT_PROVIDER_ID.test(id) || Object.hasOwn(providers, id)) throw new Error(`${where}.id "${id}" is reserved or duplicated`);
    if (typeof label !== "string" || label.trim() === "") throw new Error(`${where}.label must be a non-empty string`);
    if (typeof pubkey !== "string" || !HEX_PUBKEY.test(pubkey)) throw new Error(`${where}.agent must be a 64-character hex pubkey`);
    if (channel !== undefined && (typeof channel !== "string" || !UUID.test(channel))) throw new Error(`${where}.channel must be a UUID`);
    providers[id] = provider(agent, owner);
  }
  if (owner && !taken.includes(THREADS_ID)) providers[THREADS_ID] = threadsProvider(owner, plugin);
  return providers;
}

/** Whether `entry` is a Buzz bridge provider this module wrote. */
export function isBuzzProvider(entry) {
  return entry?.extends === "acp" && entry?.command?.[0] === "buzz" && entry?.command?.[1] === "acp-bridge";
}

/**
 * Whether `entry` is the channel-threads provider: the plugin's override, or
 * an older `extends` entry that ran the bridge with `--threads`.
 */
export function isThreadsProvider(entry) {
  return (isBuzzProvider(entry) && entry.command.includes("--threads"))
    || (entry?.extends === undefined && THREADS_LABELS.has(entry?.label) && entry?.command === undefined);
}

/**
 * `config` with its Buzz providers replaced by those for `agents`; every
 * other provider is kept. Throws, leaving `config` unchanged, when `agents`
 * is invalid.
 */
export function withAgents(config, agents, owner, plugin = pluginProviders()) {
  const current = config?.agents?.providers ?? {};
  // The threads entry is rebuilt too, so it always matches `plugin`.
  const kept = Object.fromEntries(Object.entries(current).filter(([id, entry]) => !isBuzzProvider(entry) && id !== THREADS_ID));
  const added = buzzProviders(agents, owner, Object.keys(kept), plugin);
  return { ...config, agents: { ...config.agents, providers: { ...kept, ...added } } };
}
