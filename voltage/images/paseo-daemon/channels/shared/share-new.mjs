// The keys that carry a New workspace sharing choice from the app to the daemon.

/** Agent metadata, set from the composer: `{visit, channel, provider, workspace, people}`. */
export const SHARE_KEY = "buzz-chat-share";
/** Workspace metadata, set anew on each visit of the New workspace screen and each project change. */
export const VISIT_KEY = "buzz-chat-share-visit";

/** A personal assistant provider, as `server/scrub.mjs` tells it. */
export const isNativeAssistant = (provider) => provider === "claude" || provider === "codex" ||
  (typeof provider === "string" && /^wa-[a-z2-7]{26}$/.test(provider));
