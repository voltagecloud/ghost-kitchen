import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { buildSwarmInvocation } from "./swarm-tools.mjs";

const OWNER = "a".repeat(64);
const CHANNEL = "11111111-2222-4333-8444-555555555555";
const SWARM_ID = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const PARENT = "b".repeat(64);

test("swarm_create accepts duplicate personas and emits clean buzz swarm run args", () => {
  const manifest = JSON.stringify({
    channel_id: CHANNEL,
    parent_thread_root: PARENT,
    title: "Parallel fixes",
    max_concurrency: 4,
    notify_mode: "all",
    workers: [
      { persona: "Brokkr", brief: "Fix crate A" },
      { persona: "Brokkr", brief: "Fix crate B" },
      { persona: "Tyr", roster_name: "tyr-sec", brief: "Security review" },
    ],
  });
  const [cmd, args, stdin] = buildSwarmInvocation("swarm_create", [], manifest, OWNER);
  assert.equal(cmd, "/usr/local/bin/buzz");
  assert.deepEqual(args, ["swarm", "run", "--owner", OWNER, "--manifest", "-"]);
  const parsed = JSON.parse(stdin);
  assert.equal(parsed.workers.length, 3);
  assert.equal(parsed.workers[0].persona, "Brokkr");
  assert.equal(parsed.workers[1].persona, "Brokkr");
  assert.equal(parsed.workers[2].roster_name, "tyr-sec");
});

test("swarm_add validates active swarm_id and additional duplicate workers", () => {
  const manifest = JSON.stringify({
    swarm_id: SWARM_ID,
    workers: [{ persona: "Brokkr", brief: "Fix crate C" }],
  });
  const [cmd, args, stdin] = buildSwarmInvocation("swarm_add", [], manifest, OWNER);
  assert.equal(cmd, "/usr/local/bin/buzz");
  assert.deepEqual(args, ["swarm", "add", "--owner", OWNER, "--manifest", "-"]);
  assert.equal(JSON.parse(stdin).swarm_id, SWARM_ID);
});

test("swarm_status, swarm_list, and swarm_cancel validate flags strictly", () => {
  assert.deepEqual(
    buildSwarmInvocation("swarm_status", ["--swarm-id", SWARM_ID], undefined, OWNER),
    ["/usr/local/bin/buzz", ["swarm", "status", "--swarm-id", SWARM_ID], undefined],
  );
  assert.deepEqual(
    buildSwarmInvocation(
      "swarm_list",
      ["--channel", CHANNEL, "--parent", PARENT, "--active", "--limit", "10", "--cursor", `1700000000:${SWARM_ID}`],
      undefined,
      OWNER,
    ),
    [
      "/usr/local/bin/buzz",
      ["swarm", "list", "--channel", CHANNEL, "--parent", PARENT, "--active", "--limit", "10", "--cursor", `1700000000:${SWARM_ID}`],
      undefined,
    ],
  );
  assert.throws(() => buildSwarmInvocation("swarm_list", ["--limit", "0"], undefined, OWNER));
  assert.throws(() => buildSwarmInvocation("swarm_list", ["--limit", "51"], undefined, OWNER));
  assert.throws(() => buildSwarmInvocation("swarm_list", ["--cursor", "bad"], undefined, OWNER));
  assert.deepEqual(
    buildSwarmInvocation("swarm_cancel", ["--swarm-id", SWARM_ID, "--worker", "brokkr-2"], undefined, OWNER),
    ["/usr/local/bin/buzz", ["swarm", "cancel", "--swarm-id", SWARM_ID, "--worker", "brokkr-2"], undefined],
  );
});

test("rejects malformed manifests, unknown fields, bad rosters, and missing owner", () => {
  assert.throws(() => buildSwarmInvocation("swarm_create", [], "{}", "bad-owner"), /enrolled owner/);
  assert.throws(() => buildSwarmInvocation("swarm_create", [], JSON.stringify({
    channel_id: CHANNEL, title: "x", workers: [],
  }), OWNER), /non-empty array/);
  assert.throws(() => buildSwarmInvocation("swarm_create", [], JSON.stringify({
    channel_id: CHANNEL, title: "x", extra: true, workers: [{ persona: "Brokkr", brief: "hi" }],
  }), OWNER), /unsupported fields/);
  assert.throws(() => buildSwarmInvocation("swarm_create", [], JSON.stringify({
    channel_id: CHANNEL, title: "x", workers: [{ persona: "Brokkr", roster_name: "BadUpper", brief: "hi" }],
  }), OWNER), /roster_name/);
  assert.throws(() => buildSwarmInvocation("swarm_cancel", ["--swarm-id", "not-uuid"], undefined, OWNER));
});

test("codex-config.toml forwards BUZZ_SANDBOX_MANAGER_PUBKEY to the buzz MCP server", () => {
  const toml = readFileSync(new URL("./codex-config.toml", import.meta.url), "utf8");
  const match = toml.match(/\[mcp_servers\.buzz\][\s\S]*?^env_vars\s*=\s*(\[[^\]]*\])/m);
  assert.ok(match, "expected [mcp_servers.buzz] env_vars in codex-config.toml");
  const vars = JSON.parse(match[1]);
  assert.ok(vars.includes("BUZZ_SANDBOX_MANAGER_PUBKEY"));
});
