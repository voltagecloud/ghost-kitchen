import { verifyEvent } from "nostr-tools/pure";

const HEX64_RE = /^[0-9a-f]{64}$/;
export const RELAY_SELF_CACHE_TTL_MS = 5 * 60 * 1000;

export interface WireNostrEvent {
  id: string;
  pubkey: string;
  created_at: number;
  kind: number;
  tags: string[][];
  content: string;
  sig: string;
}

interface CachedRelaySelf {
  promise: Promise<string>;
  expiresAt: number;
}

const relaySelfPubkeyCache = new Map<string, CachedRelaySelf>();

function toRelayHttpUrl(wsUrl: string): string {
  if (wsUrl.startsWith("wss://")) {
    return `https://${wsUrl.slice(6)}`;
  }
  if (wsUrl.startsWith("ws://")) {
    return `http://${wsUrl.slice(5)}`;
  }
  return wsUrl;
}

/** Clear the bounded NIP-11 `self` pubkey cache (primarily for tests). */
export function resetRelaySelfPubkeyCache(): void {
  relaySelfPubkeyCache.clear();
}

/**
 * Fetch and validate the relay's own signing pubkey (`self`) from its NIP-11
 * document with a bounded cache TTL so key rotations take effect without a
 * page reload.
 */
export async function fetchRelaySelfPubkey(
  wsUrl: string,
  now: () => number = Date.now,
  fetchFn: typeof fetch = fetch,
): Promise<string> {
  const currentMs = now();
  const cached = relaySelfPubkeyCache.get(wsUrl);
  if (cached && currentMs < cached.expiresAt) {
    return cached.promise;
  }

  const pending = (async () => {
    const response = await fetchFn(toRelayHttpUrl(wsUrl), {
      headers: { Accept: "application/nostr+json" },
    });
    if (!response.ok) {
      throw new Error(
        `Failed to fetch relay NIP-11 metadata (${response.status})`,
      );
    }
    const doc = (await response.json()) as { self?: unknown };
    const selfPubkey =
      typeof doc?.self === "string" ? doc.self.trim().toLowerCase() : "";
    if (!HEX64_RE.test(selfPubkey)) {
      throw new Error(
        "Relay NIP-11 metadata did not expose a valid self pubkey",
      );
    }
    return selfPubkey;
  })().catch((error) => {
    const current = relaySelfPubkeyCache.get(wsUrl);
    if (current?.promise === pending) {
      relaySelfPubkeyCache.delete(wsUrl);
    }
    throw error;
  });

  relaySelfPubkeyCache.set(wsUrl, {
    promise: pending,
    expiresAt: currentMs + RELAY_SELF_CACHE_TTL_MS,
  });
  return pending;
}

function hasValidWireShape(event: unknown): event is WireNostrEvent {
  if (!event || typeof event !== "object") {
    return false;
  }
  const candidate = event as Record<string, unknown>;
  if (
    typeof candidate.id !== "string" ||
    typeof candidate.pubkey !== "string" ||
    typeof candidate.created_at !== "number" ||
    typeof candidate.kind !== "number" ||
    typeof candidate.content !== "string" ||
    typeof candidate.sig !== "string" ||
    !Array.isArray(candidate.tags)
  ) {
    return false;
  }
  return candidate.tags.every(
    (tag) =>
      Array.isArray(tag) && tag.every((entry) => typeof entry === "string"),
  );
}

/**
 * Verify that an unvalidated wire event is a well-formed kind:30618 ref-state
 * event carrying a valid Nostr signature from the relay's NIP-11 `self` pubkey
 * and targeting the requested repository `d` tag.
 */
export function isAuthenticRepoRefEvent(
  event: unknown,
  relayPubkey: string,
  repoId: string,
): event is WireNostrEvent {
  if (!hasValidWireShape(event)) {
    return false;
  }
  if (event.kind !== 30618 || event.pubkey !== relayPubkey) {
    return false;
  }
  const matchesRepo = event.tags.some(
    (tag) => tag.length >= 2 && tag[0] === "d" && tag[1] === repoId,
  );
  if (!matchesRepo) {
    return false;
  }
  try {
    return verifyEvent({
      id: event.id,
      pubkey: event.pubkey,
      created_at: event.created_at,
      kind: event.kind,
      tags: event.tags,
      content: event.content,
      sig: event.sig,
    });
  } catch {
    return false;
  }
}

/** Filter raw wire events down to verified ref-state events for `repoId`. */
export function filterAuthenticRepoRefEvents(
  events: readonly unknown[],
  relayPubkey: string,
  repoId: string,
): WireNostrEvent[] {
  return events.filter((event): event is WireNostrEvent =>
    isAuthenticRepoRefEvent(event, relayPubkey, repoId),
  );
}
