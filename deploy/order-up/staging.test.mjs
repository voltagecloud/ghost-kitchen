import assert from "node:assert/strict";
import test from "node:test";
import { stagingRequest } from "../../voltage/images/paseo-daemon/order-up.mjs";

const id = "22222222-2222-4222-8222-222222222222";
const sha = "a".repeat(40);
const path = `/api/v1/releases/ghost-kitchen/staging/${id}`;

test("Paseo sends only fixed staging scope", () => {
  assert.deepEqual(stagingRequest("release_status", [id]), { method: "GET", path });
  assert.deepEqual(stagingRequest("release_staging", [id, sha, "buzz-sandbox-reaper", "buzz-agent"]), {
    method: "POST", path,
    body: { repository: "voltagecloud/ghost-kitchen", environment: "staging", sha,
      images: ["buzz-agent", "buzz-sandbox-reaper"] },
  });
  for (const args of [[id], [id, sha], [id, "main", "buzz-agent"], ["../", sha, "buzz-agent"],
    [id, sha, "buzz-agent", "buzz-agent"], [id, sha, "production"]]) {
    assert.throws(() => stagingRequest("release_staging", args));
  }
  assert.throws(() => stagingRequest("release_staging", [id, sha, "buzz-agent"], "{}"));
  assert.throws(() => stagingRequest("release_status", [id, sha]));
});
