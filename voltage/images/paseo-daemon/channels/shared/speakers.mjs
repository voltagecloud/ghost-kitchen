// Speaker labels for shared-thread sessions: what the client and server share.
//
// The bridge gives each Buzz post it shows as agent text the message ID
// `buzz-event:<event id>` (`EVENT_MESSAGE_PREFIX` in
// crates/buzz-cli/src/commands/acp_bridge/wire.rs). The client turns such a
// message into a speaker row and asks the server who signed that event. The
// `[Name]` text in front of the post is only the textual fallback; nothing
// reads a speaker from it.

export const SPEAKER_KIND = "buzz-speaker";
export const SPEAKER_VERSION = 1;

const MARKER = /^buzz-event:([0-9a-f]{64})$/;

/** The event id an assistant message ID marks, or null. */
export function markedEvent(messageId) {
  return typeof messageId === "string" ? MARKER.exec(messageId)?.[1] ?? null : null;
}

/**
 * The speaker row for a timeline item, or undefined to leave the item as it
 * is. Only an assistant message with a marker becomes a row. The row keeps the
 * text, so the renderer can show it until, or unless, the speaker is verified.
 */
/** @returns {{ items: { type: "plugin", kind: string, version: number, data: { event: string, text: string } }[] } | undefined} */
export function speakerItems(item) {
  const event = item?.type === "assistant_message" ? markedEvent(item.messageId) : null;
  if (!event || typeof item.text !== "string") return undefined;
  return { items: [{ type: "plugin", kind: SPEAKER_KIND, version: SPEAKER_VERSION, data: { event, text: item.text } }] };
}

/**
 * The bridge text of a post without the blank lines the bridge wraps around
 * it (`"\n\n[Label] body\n\n"`). Whitespace inside the post is kept.
 */
export function unwrapped(text) {
  const start = text.startsWith("\n\n") ? 2 : 0;
  const end = text.endsWith("\n\n") && text.length - 2 >= start ? text.length - 2 : text.length;
  return text.slice(start, end);
}

/** The visible role of a verified speaker. */
export function roleLabel(role) {
  return role === "agent" ? "Agent" : role === "you" ? "You" : "Person";
}

/**
 * The client's memory of speaker lookups, so a row that scrolls away and back
 * shows its speaker at once. `lookup(agentId, event, binding)` returns one
 * promise per event of a session and binding: a pending or verified one is reused; a failed one for
 * `retryMs`, after which a new request is made. Verified answers are kept up
 * to `maxEntries` and `maxBytes` of content, oldest dropped first. The daemon
 * keeps nothing (server/speakers.mjs); this holds only what the app received.
 */
export function createSpeakerCache({ request, retryMs = 30_000, maxEntries = 500, maxBytes = 1024 * 1024, now = Date.now }) {
  const entries = new Map();
  let bytes = 0;
  const drop = (key) => {
    const entry = entries.get(key);
    if (!entry) return;
    entries.delete(key);
    bytes -= entry.bytes;
  };
  const trim = () => {
    for (const key of entries.keys()) {
      if (entries.size <= maxEntries && bytes <= maxBytes) break;
      drop(key);
    }
  };
  return {
    /** `binding` names the session's recorded channel and thread; a new binding asks again. */
    lookup(agentId, event, binding = "") {
      const key = `${agentId}/${event}/${binding}`;
      const kept = entries.get(key);
      if (kept && (kept.failedAt === null || now() - kept.failedAt < retryMs)) return kept.promise;
      drop(key);
      const entry = { promise: Promise.resolve().then(() => request(agentId, event)), failedAt: null, bytes: 0 };
      entries.set(key, entry);
      entry.promise.then((speaker) => {
        if (entries.get(key) !== entry) return;
        entry.bytes = typeof speaker?.content === "string" ? speaker.content.length * 2 : 0;
        bytes += entry.bytes;
        trim();
      }, () => {
        if (entries.get(key) === entry) entry.failedAt = now();
      });
      trim();
      return entry.promise;
    },
    get size() { return entries.size; },
    get bytes() { return bytes; },
  };
}
