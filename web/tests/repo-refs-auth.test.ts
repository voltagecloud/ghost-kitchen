import assert from "node:assert/strict";
import test from "node:test";
import {
  finalizeEvent,
  generateSecretKey,
  getPublicKey,
} from "nostr-tools/pure";
import {
  fetchRelaySelfPubkey,
  filterAuthenticRepoRefEvents,
  isAuthenticRepoRefEvent,
  RELAY_SELF_CACHE_TTL_MS,
  resetRelaySelfPubkeyCache,
} from "../src/features/repos/repo-refs-auth.ts";

function makeSignedRefEvent(secretKey: Uint8Array, repoId: string) {
  return finalizeEvent(
    {
      kind: 30618,
      created_at: 1_700_000_000,
      tags: [
        ["d", repoId],
        ["HEAD", "ref: refs/heads/main"],
        ["refs/heads/main", "deadbeef".repeat(5)],
      ],
      content: "",
    },
    secretKey,
  );
}

test("accepts valid signed kind:30618 ref event for target repo", () => {
  const sk = generateSecretKey();
  const relayPubkey = getPublicKey(sk);
  const event = makeSignedRefEvent(sk, "acme/repo");

  assert.equal(isAuthenticRepoRefEvent(event, relayPubkey, "acme/repo"), true);
});

test("rejects ref event with invalid signature", () => {
  const sk = generateSecretKey();
  const relayPubkey = getPublicKey(sk);
  const valid = makeSignedRefEvent(sk, "acme/repo");
  const forged = {
    ...valid,
    sig: `${valid.sig.slice(0, -1)}${valid.sig.endsWith("0") ? "1" : "0"}`,
  };

  assert.equal(
    isAuthenticRepoRefEvent(forged, relayPubkey, "acme/repo"),
    false,
  );
});

test("rejects valid same-signer event for a different repository", () => {
  const sk = generateSecretKey();
  const relayPubkey = getPublicKey(sk);
  const otherRepoEvent = makeSignedRefEvent(sk, "acme/other-repo");

  assert.equal(
    isAuthenticRepoRefEvent(otherRepoEvent, relayPubkey, "acme/repo"),
    false,
  );
});

test("malformed wire events alongside a valid event do not abort filtering", () => {
  const sk = generateSecretKey();
  const relayPubkey = getPublicKey(sk);
  const valid = makeSignedRefEvent(sk, "acme/repo");

  const rawEvents: unknown[] = [
    null,
    { kind: 30618, pubkey: relayPubkey },
    {
      ...valid,
      tags: [null, ["d", "acme/repo"]],
    },
    valid,
  ];

  const accepted = filterAuthenticRepoRefEvents(
    rawEvents,
    relayPubkey,
    "acme/repo",
  );
  assert.deepEqual(accepted, [valid]);
});

test("NIP-11 self pubkey cache refreshes after TTL on relay key rotation", async () => {
  resetRelaySelfPubkeyCache();
  const wsUrl = "wss://relay.example.test";
  const keyA = "a".repeat(64);
  const keyB = "b".repeat(64);
  let clock = 1_000_000;
  let calls = 0;

  const mockFetch = (async () => {
    calls += 1;
    const self = calls === 1 ? keyA : keyB;
    return new Response(JSON.stringify({ self }), {
      status: 200,
      headers: { "Content-Type": "application/nostr+json" },
    });
  }) as typeof fetch;

  const first = await fetchRelaySelfPubkey(wsUrl, () => clock, mockFetch);
  assert.equal(first, keyA);
  assert.equal(calls, 1);

  // Within TTL, cached value is reused without hitting the network.
  clock += RELAY_SELF_CACHE_TTL_MS - 1;
  const cached = await fetchRelaySelfPubkey(wsUrl, () => clock, mockFetch);
  assert.equal(cached, keyA);
  assert.equal(calls, 1);

  // Past TTL, key rotation at the same relay URL is picked up cleanly.
  clock += 1;
  const rotated = await fetchRelaySelfPubkey(wsUrl, () => clock, mockFetch);
  assert.equal(rotated, keyB);
  assert.equal(calls, 2);
});
