// What the plugin's client and server share about channel threads: the
// thread-mode provider, the agent metadata that names a session's channel,
// and the bridge's mention rules.
//
// The rules must match `buzz messages send` (`prepare_message` and
// `resolve_content_mentions` in crates/buzz-cli/src/commands/messages.rs, with
// `strip_code_regions`, `extract_at_mentions_with_known` and
// `extract_nostr_uris` in crates/buzz-sdk/src/mentions.rs), which the bridge
// runs for every thread-mode prompt:
// - Mentions come from the text outside code blocks and code spans.
// - Each `nostr:npub1…` reference (NIP-27) wakes the key it encodes. A key
//   that is not a channel member fails the message.
// - A member's name is the profile's `display_name`, or `name` only when the
//   profile has no `display_name` key. An empty or non-string name is no name.
// - Names compare ASCII case-insensitively.
// - An `@Name` that belongs to exactly one channel member wakes that member.
// - An `@Name` that matches no member or several members fails the message,
//   and nothing posts, unless the text also holds a `nostr:npub1…` reference.
//   Any reference counts as an explicit mention, and the bridge then posts
//   such an `@Name` as plain text that wakes no one.
// The thread-session composer has no send hook, so only the bridge checks what
// is sent. The pickers here use the rule to offer only what wakes the chosen
// member (`insertableMembers`).

/** The provider that joins channel threads (providers.mjs `THREADS_ID`). */
export const PROVIDER = "buzz-threads";
/** Agent metadata key that holds the channel of a thread session. */
export const CHANNEL_KEY = "buzz-channels.channel";

const asciiLower = (text) => text.replace(/[A-Z]/g, (ch) => ch.toLowerCase());
const asciiSpace = (ch) => ch === " " || ch === "\t" || ch === "\n" || ch === "\f" || ch === "\r";
const nameChar = (ch) => /[A-Za-z0-9._-]/.test(ch);
const boundary = (ch) => ch === undefined || asciiSpace(ch) || ",;.!?:)]}".includes(ch);
const utf8Length = (text) => {
  let bytes = 0;
  for (const ch of text) {
    const code = ch.codePointAt(0);
    bytes += code < 0x80 ? 1 : code < 0x800 ? 2 : code < 0x10000 ? 3 : 4;
  }
  return bytes;
};

/** The name a profile answers to, or null when it has none. */
export function profileName(profile) {
  if (!profile || typeof profile !== "object" || Array.isArray(profile)) return null;
  const value = Object.hasOwn(profile, "display_name") ? profile.display_name : profile.name;
  return typeof value === "string" && value !== "" ? value : null;
}

/** Whether `pos` starts a line, ignoring ASCII whitespace before it. */
function lineStart(content, pos) {
  const start = pos === 0 ? 0 : content.lastIndexOf("\n", pos - 1) + 1;
  for (let i = start; i < pos; i++) if (!asciiSpace(content[i])) return false;
  return true;
}

/** `content` with fenced code blocks and inline code spans replaced by one space each. */
export function stripCodeRegions(content) {
  let out = "";
  let i = 0;
  while (i < content.length) {
    if (content.startsWith("```", i) && lineStart(content, i)) {
      const lineEnd = content.indexOf("\n", i + 3);
      let from = lineEnd < 0 ? content.length : lineEnd + 1;
      let end = content.length;
      while (from < content.length) {
        const close = content.indexOf("```", from);
        if (close < 0) break;
        if (lineStart(content, close)) {
          const newline = content.indexOf("\n", close + 3);
          end = newline < 0 ? content.length : newline + 1;
          break;
        }
        from = close + 3;
      }
      out += " ";
      i = end;
      continue;
    }
    if (content[i] === "`" && i + 1 < content.length) {
      const close = content.indexOf("`", i + 1);
      if (close >= 0 && !content.slice(i + 1, close).includes("\n")) {
        out += " ";
        i = close + 1;
        continue;
      }
    }
    out += content[i];
    i += 1;
  }
  return out;
}

/** The lowercased `@` names in `content`, trying `known` names longest first. */
export function extractMentions(content, known) {
  if (!content.includes("@")) return [];
  const sorted = known.filter((name) => name.trim() !== "")
    .map((name) => ({ name, bytes: utf8Length(name) }))
    .sort((a, b) => b.bytes - a.bytes)
    .map(({ name }) => name);
  const names = [];
  for (let at = content.indexOf("@"); at >= 0; at = content.indexOf("@", at + 1)) {
    if (at > 0 && !asciiSpace(content[at - 1])) continue;
    const rest = content.slice(at + 1);
    if (rest === "") continue;
    const match = sorted.find((name) => rest.length >= name.length
      && asciiLower(rest.slice(0, name.length)) === asciiLower(name) && boundary(rest[name.length]));
    let name;
    if (match !== undefined) name = asciiLower(match);
    else {
      let end = 0;
      while (end < rest.length && nameChar(rest[end])) end += 1;
      if (end === 0) continue;
      name = asciiLower(rest.slice(0, end));
    }
    if (!names.includes(name)) names.push(name);
  }
  return names;
}

/** Members by lowercased name; each member counts once. */
function byName(members) {
  const index = new Map();
  const seen = new Set();
  for (const member of members) {
    if (member.name === null || seen.has(member.pubkey)) continue;
    seen.add(member.pubkey);
    const key = asciiLower(member.name);
    index.set(key, [...(index.get(key) ?? []), member.pubkey]);
  }
  return index;
}

/** The rule for one member list, applied to any number of texts. */
function resolver(members) {
  const index = byName(members);
  let memberUris;
  const known = members.filter((member) => member.name !== null).map((member) => member.name);
  return (content) => {
    const result = { mentions: [], unknown: [], ambiguous: [] };
    const stripped = stripCodeRegions(content);
    // The bridge also turns NIP-19 references into p tags. Match the references
    // this picker can insert against the current roster.
    const mentioned = new Set();
    for (const [uri] of stripped.matchAll(/nostr:npub1[0-9a-zA-Z]{58}/g)) {
      memberUris ??= new Map(members.filter((member) => /^[0-9a-f]{64}$/.test(member.pubkey))
        .map((member) => [memberUri(member.pubkey), member]));
      const member = memberUris.get(uri.toLowerCase());
      if (!member || mentioned.has(member.pubkey)) continue;
      mentioned.add(member.pubkey);
      result.mentions.push({ name: asciiLower(member.name ?? ""), pubkey: member.pubkey });
    }
    for (const name of extractMentions(stripped, known)) {
      const candidates = index.get(name) ?? [];
      if (candidates.length === 1) {
        if (!mentioned.has(candidates[0])) result.mentions.push({ name, pubkey: candidates[0] });
      } else if (candidates.length === 0) result.unknown.push(name);
      else result.ambiguous.push({ name, candidates });
    }
    return result;
  };
}

/**
 * Apply the rule to `content` for channel `members` (`[{pubkey, name}]`).
 * `mentions` holds the members the message wakes. The message may post only
 * when `unknown` and `ambiguous` are both empty.
 */
export function resolveMentions(content, members) {
  return resolver(members)(content);
}

/**
 * Whether no picker may offer a member with this name, not even by reference:
 * a control character can disguise the label, and a label that holds `nostr:`
 * can pass for a reference to another key.
 */
const unsafeName = (name) => /\p{Cc}/u.test(name) || /nostr:/i.test(name);

/**
 * Whether a picker may insert `@Name ` for a member of `members`. By the rules
 * above, that text must wake exactly that member and no one else, and nothing
 * typed later may change whom it wakes. So no longer name may continue it after
 * whitespace (`@Bob ` followed by `Smith` wakes Bob Smith). The name must hold
 * no backtick, which a backtick typed later could pair with to hide the rest of
 * the name in a code span, and must not end in whitespace, which goes when the
 * draft is trimmed. A name that fails, or that another member shares, or that
 * holds another `@Name`, is not insertable as `@Name`; `mentionOptions` offers
 * that member by its `nostr:npub1…` reference instead. An unsafe name
 * (`unsafeName`) is never insertable either: a name that holds a reference
 * would also wake that reference's key, and the bridge would then post an
 * unresolved `@Name` elsewhere in the text as plain text.
 */
export function insertableMembers(members) {
  const resolve = resolver(members);
  const names = members.filter((member) => member.name !== null).map((member) => asciiLower(member.name));
  return (member) => {
    if (member.name === null || unsafeName(member.name) || member.name.includes("`") || /\s$/.test(member.name)) return false;
    const own = asciiLower(member.name);
    if (names.some((name) => name.length > own.length && name.startsWith(own) && asciiSpace(name[own.length]))) return false;
    const { mentions, unknown, ambiguous } = resolve(`@${member.name} `);
    return unknown.length === 0 && ambiguous.length === 0 && mentions.length === 1 && mentions[0].pubkey === member.pubkey;
  };
}

/**
 * The channel summary of the workspace at `directory`, or null. The whole
 * directory must equal a summary's `path`: a project elsewhere whose last
 * components are `workspaces/<name>` is not that workspace.
 */
export function channelOf(snapshot, directory) {
  if (!snapshot || typeof directory !== "string") return null;
  const exact = directory.length > 1 ? directory.replace(/\/+$/, "") : directory;
  const matches = snapshot.channels.filter((channel) => channel.path === exact);
  return matches.length === 1 ? matches[0] : null;
}

// Reserved alongside buzz-threads. This is only a creation target, never a session.
export const ASSISTANT_PROVIDER = "buzz-assistant";

/**
 * Whether `provider` is a native personal assistant: the profile's Claude or
 * Codex, or a work account provider (usage/server/work-accounts.mjs
 * WORK_ACCOUNT_PROVIDER_ID). Gemini work accounts share the account pattern;
 * the plugin cannot tell them apart and offers them the same reference-only
 * suggestions, which post nothing.
 */
export const isPersonalProvider = (provider) =>
  typeof provider === "string" && /^(claude|codex|wa-[a-z2-7]{26})$/.test(provider);

/**
 * Enabled native candidates for one hosted assistant.
 * Only the daemon's enabled providers participate. Never infer a grant from
 * a display name, profile, session label or historical provider.
 */
export function personalAssistantProviders(providers = {}) {
  const accounts = Object.keys(providers).filter((id) => id.startsWith("wa-") && isPersonalProvider(id));
  return ["claude", "codex", ...accounts].filter((id) => {
    const provider = providers[id];
    if (!Object.hasOwn(providers, id) || provider?.enabled !== true) return false;
    return !(provider.command?.[0] === "buzz" && provider.command[1] === "acp-bridge");
  });
}

const trimSlashes = (directory) => (directory.length > 1 ? directory.replace(/\/+$/, "") : directory);

/**
 * The one channel a personal chat may take suggestions from, or null. The
 * snapshot must be live, the Paseo workspace's directory and the agent's
 * working directory must be the same string, and exactly one channel summary
 * must have that path. A summary that says the viewer cannot post is no match.
 */
export function privateChannelOf(snapshot, directory, cwd) {
  if (!snapshot || snapshot.status !== "live" || typeof directory !== "string" || typeof cwd !== "string") return null;
  if (!directory || trimSlashes(directory) !== trimSlashes(cwd)) return null;
  const path = trimSlashes(directory);
  const found = snapshot.channels.filter((channel) => channel.path === path);
  return found.length === 1 && found[0].canPost !== false && typeof found[0].channel === "string" ? found[0] : null;
}

/**
 * A picker option for a private chat: always the `nostr:npub1…` reference of
 * the member's key, never `@Name`, so the draft names a member by key and no
 * later edit changes whom it refers to. Null for a key that is not hex.
 */
export function privateOption(option) {
  return /^[0-9a-f]{64}$/.test(option.id) ? { ...option, text: memberUri(option.id) } : null;
}

/**
 * The text a composer control inserts for a mention into a composer holding
 * `prompt`. The control cannot see the cursor, so text in the prompt gets a
 * leading space: `@` right after a word (`hi@Bob`) is no mention.
 */
export function mentionText(mention, prompt) {
  return `${prompt ? " " : ""}${mention} `;
}

/** Encode the roster's hex keys as NIP-19 npub references (Bech32). */
export function memberUri(pubkey) {
  const alphabet = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
  const generators = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
  const words = [];
  let bits = 0;
  let buffer = 0;
  for (let i = 0; i < pubkey.length; i += 2) {
    buffer = (buffer << 8) | Number.parseInt(pubkey.slice(i, i + 2), 16);
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      words.push((buffer >>> bits) & 31);
    }
  }
  if (bits) words.push((buffer << (5 - bits)) & 31);

  const prefix = Array.from("npub", (char) => char.charCodeAt(0));
  let checksum = 1;
  for (const word of [...prefix.map((code) => code >>> 5), 0, ...prefix.map((code) => code & 31), ...words, 0, 0, 0, 0, 0, 0]) {
    const top = checksum >>> 25;
    checksum = ((checksum & 0x1ffffff) << 5) ^ word;
    generators.forEach((generator, bit) => { if ((top >>> bit) & 1) checksum ^= generator; });
  }
  checksum ^= 1;
  for (let shift = 25; shift >= 0; shift -= 5) words.push((checksum >>> shift) & 31);
  return `nostr:npub1${words.map((word) => alphabet[word]).join("")}`;
}

/** The trailing @ token. Match only where the bridge permits a mention. */
export function typedMention(prompt) {
  const match = /(^|[ \t\n\r\f])@([^\s@]*)$/.exec(prompt);
  if (!match || !stripCodeRegions(prompt).endsWith(`@${match[2]}`)) return null;
  return { start: match.index + match[1].length, query: match[2] };
}

/** Replace the current trailing token, preserving all text before its @. */
export function completeMention(prompt, option) {
  const typed = typedMention(prompt);
  if (!typed || !option.name.toLowerCase().startsWith(typed.query.toLowerCase())) return null;
  return `${prompt.slice(0, typed.start)}${option.text} `;
}

/**
 * Picker options for one channel's roster. A member whose `@Name ` is
 * insertable gets that text. Any other named member with a valid key gets its
 * `nostr:npub1…` reference, which wakes exactly that member whatever text
 * follows, and a label with a key suffix. Members without a name, or with an
 * unsafe one, get no option.
 */
export function mentionOptions(members) {
  const canInsert = insertableMembers(members);
  const suffixCounts = new Map();
  for (const { pubkey } of members) {
    const suffix = pubkey.slice(-8);
    suffixCounts.set(suffix, (suffixCounts.get(suffix) ?? 0) + 1);
  }
  return members.flatMap((member) => {
    const { name, pubkey, role } = member;
    if (name === null || unsafeName(name)) return [];
    const insertable = canInsert(member);
    if (!insertable && !/^[0-9a-f]{64}$/.test(pubkey)) return [];
    const suffix = pubkey.slice(-8);
    const keyLabel = suffixCounts.get(suffix) === 1 ? suffix : pubkey;
    return [{
      id: pubkey, name, text: insertable ? `@${name}` : memberUri(pubkey),
      label: insertable ? name : `${name} (${keyLabel})`,
      description: role === "bot" ? "Agent" : undefined,
    }];
  }).sort((a, b) => a.name.localeCompare(b.name) || a.id.localeCompare(b.id));
}

/** Cap the list while keeping all members searchable by their name prefix. */
export function mentionSuggestions(options, typed, limit) {
  if (!typed) return [];
  const query = typed.query.toLowerCase();
  return options.filter((option) => option.name.toLowerCase().startsWith(query)).slice(0, limit);
}

/**
 * Whether the buzz-channels plugin owns the `buzz-threads` provider: the
 * daemon's `BUZZ_PASEO_PLUGIN_PROVIDERS=1` (providers.mjs `pluginProviders`).
 */
export const pluginOwnsThreads = (env = globalThis.process?.env ?? {}) => env.BUZZ_PASEO_PLUGIN_PROVIDERS === "1";

/**
 * The id `paseo import` takes for a thread session. Paseo 0.21 imports a
 * plugin provider's session only by its encoded persistence handle,
 * `plugin:{"version":1,"data":{"sessionId":…}}`, and refuses a bare id
 * ("Invalid plugin provider persistence handle"). A config.json provider
 * takes the bare id.
 */
export function importId(sessionId, plugin = pluginOwnsThreads()) {
  return plugin ? `plugin:${JSON.stringify({ version: 1, data: { sessionId } })}` : sessionId;
}

/**
 * The ACP session id of a Paseo agent's persistence handle. A plugin
 * provider's handle keeps it in `metadata.pluginProviderPersistence.data`,
 * and its `sessionId` is the encoded handle; a config.json provider's
 * `sessionId` is the id itself.
 */
export function sessionIdOf(handle) {
  const id = handle?.metadata?.pluginProviderPersistence?.data?.sessionId;
  return typeof id === "string" ? id : handle?.sessionId;
}

export const isOrderUpExpediterText = (content) => {
  if (typeof content !== "string") return false;
  const lower = content.toLowerCase();
  return (
    lower.startsWith("[order up expediter ·") ||
    lower.startsWith("you are the **order up expediter** thread") ||
    lower.startsWith("**order up expediter** (") ||
    lower.startsWith("order up expediter ·")
  );
};

export const isOrderUpWorkerText = (content) =>
  typeof content === "string" &&
  (content.startsWith("[order-up-worker ") ||
    content.startsWith("order up task ") ||
    content.startsWith("order up independent review ") ||
    isOrderUpExpediterText(content));
