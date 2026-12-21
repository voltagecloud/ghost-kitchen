import { useQuery } from "@tanstack/react-query";
import { type NostrEvent, queryEvents } from "@/shared/lib/nostr-client";
import { relayWsUrl } from "@/shared/lib/relay-url";
import {
  fetchRelaySelfPubkey,
  filterAuthenticRepoRefEvents,
  isAuthenticRepoRefEvent,
  RELAY_SELF_CACHE_TTL_MS,
  resetRelaySelfPubkeyCache,
} from "./repo-refs-auth";
import { dedup } from "./use-repos";

export {
  fetchRelaySelfPubkey,
  filterAuthenticRepoRefEvents,
  isAuthenticRepoRefEvent,
  RELAY_SELF_CACHE_TTL_MS,
  resetRelaySelfPubkeyCache,
};

export interface RepoRefs {
  branches: string[];
  tags: string[];
  head: { ref: string; sha: string } | null;
}

function parseRefs(events: NostrEvent[]): RepoRefs {
  const latest = dedup(events);
  const branches: string[] = [];
  const tags: string[] = [];
  let head: RepoRefs["head"] = null;

  for (const event of latest) {
    for (const tag of event.tags) {
      const [name, value] = tag;
      if (!name || !value) continue;

      if (name === "HEAD" && value.startsWith("ref: refs/heads/")) {
        // HEAD points to a branch ref — find its SHA from a matching branch tag
        const branchName = value.replace("ref: refs/heads/", "");
        head = { ref: branchName, sha: "" };
      } else if (name.startsWith("refs/heads/")) {
        branches.push(name.replace("refs/heads/", ""));
      } else if (name.startsWith("refs/tags/")) {
        tags.push(name.replace("refs/tags/", ""));
      }
    }
  }

  // Resolve HEAD SHA from the matching branch
  if (head) {
    for (const event of latest) {
      for (const tag of event.tags) {
        if (tag[0] === `refs/heads/${head.ref}` && tag[1]) {
          head = { ref: head.ref, sha: tag[1] };
          break;
        }
      }
      if (head.sha) break;
    }
  }

  return { branches, tags, head };
}

async function fetchRepoRefs(repoId: string): Promise<RepoRefs> {
  const wsUrl = relayWsUrl();
  const relayPubkey = await fetchRelaySelfPubkey(wsUrl);
  const events = await queryEvents(wsUrl, {
    kinds: [30618],
    authors: [relayPubkey],
    "#d": [repoId],
  });
  return parseRefs(filterAuthenticRepoRefEvents(events, relayPubkey, repoId));
}

export function useRepoRefs(repoId: string, { preview = false } = {}) {
  const mockRefs: RepoRefs = {
    branches: ["main"],
    tags: ["v0.1.0"],
    head: { ref: "main", sha: "a".repeat(40) },
  };

  return useQuery({
    queryKey: preview ? ["repo-refs", "mock", repoId] : ["repo-refs", repoId],
    queryFn: preview ? async () => mockRefs : () => fetchRepoRefs(repoId),
    initialData: preview ? mockRefs : undefined,
    staleTime: 60_000,
  });
}
