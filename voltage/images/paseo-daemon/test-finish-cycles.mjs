// Checks the patched follow decision in the built image (or in copied files).
// Usage: node test-finish-cycles.mjs [following.js]
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const dir = "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/finish-subscriptions";
const followingPath = process.argv[2] ?? `${dir}/internal/following.js`;
const indexPath = process.argv[3] ?? `${dir}/index.js`;
const { createFollowing } = await import(followingPath);

const index = readFileSync(indexPath, "utf8");
assert.match(index, /awaitsDelegates\(record\.childAgentId, new Set\(\[record\.callerAgentId\]\), observer\)/);
assert.match(index, /buzzMutualFollow: \(\) =>/);

const store = { put: async () => {} };
const idle = { status: "idle", final: "done", lastMessage: "done", error: null };
function following(mutual, pending) {
  return createFollowing({
    records: [{ id: "s", callerAgentId: "a", childAgentId: "b" }],
    store,
    limitMs: 60_000,
    pendingWork: () => pending.value,
    reasonFor: (outcome) => (outcome.status === "error" ? "errored" : "finished"),
    buzzMutualFollow: () => mutual,
  });
}

// Mutual follow with pending work: keep watching, but send no notice.
const pending = { value: ["delegated agents"] };
const mutual = following(true, pending);
assert.deepEqual(await mutual.decide(idle), { done: false });
// Once the child settles, the caller hears the final result.
pending.value = [];
const settled = await mutual.decide(idle);
assert.equal(settled.done, true);
assert.equal(settled.notice?.reason, "finished");

// Errors still reach the caller during a mutual follow.
const errored = await following(true, { value: ["delegated agents"] }).decide({ ...idle, status: "error" });
assert.equal(errored.notice?.reason, "errored");
assert.equal(errored.done, true);

// One-way follows keep the upstream intermediate notice.
const oneWay = await following(false, { value: ["delegated agents"] }).decide(idle);
assert.equal(oneWay.done, false);
assert.deepEqual(oneWay.notice?.pendingWork, ["delegated agents"]);

console.log("finish-subscription cycle patch ok");
