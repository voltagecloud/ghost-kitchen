// The `buzz-threads` provider, registered by this plugin so its transformer
// can turn the bridge's `_buzz/thread_item` notifications into the native
// thread view (voltage/paseo-public-workspaces.md, Decision 9).
//
// The bridge keeps what the config.json entry gave it: no secrets beyond the
// gateway key and relay URL in its environment, and no file or
// terminal access (Paseo's ACP client offers none to plugin providers). The
// `env` wrapper blanks the daemon secrets the bridge does not use; the
// daemon's config.json entry (providers.mjs `threadsProvider`) blanks the same
// names again. Paseo may include MCP configuration in session/load. The
// thread bridge selects sessionId, cwd and the thread-items capability only.
//
// While config.json holds the full `extends: "acp"` entry (the default), the
// daemon keeps that entry and ignores this registration ("Plugin provider
// shadowed by configured provider"). With BUZZ_PASEO_PLUGIN_PROVIDERS=1 the
// entry is an override without `extends`, and this registration runs.

import { threadItemsTransformer } from "../shared/thread-view.mjs";

/** The provider id (providers.mjs `THREADS_ID`). */
export const THREADS_ID = "buzz-threads";
export const THREADS_LABEL = "Buzz threads";
/** Daemon secrets the bridge never needs; providers.mjs blanks the same list. */
export const BLANKED_ENV = Object.freeze([
  "PASEO_PASSWORD", "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_ACCESS_TOKEN", "GITHUB_READ_TOKEN", "GH_TOKEN", "github_read_token",
  "ORDER_UP_API_TOKEN", "BUZZ_LIFIC_INTAKE", "BUZZ_LIFIC_KEY_FILE",
]);
const HEX_PUBKEY = /^[0-9a-f]{64}$/;
/**
 * The one model the daemon's override preselects (providers.mjs
 * `BRIDGE_MODEL`). The bridge offers no ACP model option, so Paseo's ACP
 * connection would fail every session open that names it.
 */
export const THREADS_MODEL = "buzz";

/** The bridge command line for `owner`, with the unused secrets blanked. */
export function threadsCommand(owner) {
  if (!HEX_PUBKEY.test(owner)) throw new Error("BUZZ_PASEO_OWNER must be a 64-character hex pubkey");
  return ["env", ...BLANKED_ENV.map((name) => `${name}=`), "buzz", "acp-bridge", "--threads", "--owner", owner];
}

/**
 * Register `buzz-threads` through `runAcpProvider` (from
 * `@getpaseo/plugin/server/acp`). Returns whether it registered. Without it,
 * only a full config.json entry gives the daemon a thread provider.
 */
export function registerThreadsProvider(server, sdk, owner, log = () => {}) {
  if (typeof server?.registerProvider !== "function" || typeof sdk?.runAcpProvider !== "function") {
    log("cannot register the buzz-threads plugin provider; only a config.json entry can provide it");
    return false;
  }
  server.registerProvider(sdk.runAcpProvider({
    id: THREADS_ID,
    label: THREADS_LABEL,
    description: "Join a thread of your Buzz workspace channels",
    // No icon: Paseo reads `icon` as a plugin-relative SVG file and stops the
    // whole plugin when that file is missing.
    command: threadsCommand(owner),
    transformers: [threadItemsTransformer({ log }), threadsModelTransformer()],
  }));
  return true;
}

/**
 * Accepts the preselected model as already applied. Any other model change
 * passes to the connection, which refuses it: the bridge has no model choice.
 */
export function threadsModelTransformer() {
  return {
    async configure(change) {
      return change?.target === "model" && change.value === THREADS_MODEL ? "handled" : "pass";
    },
  };
}
