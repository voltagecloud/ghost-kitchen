import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  buildMemoryInvocation,
  isMemoryOperation,
  MEMORY_NEEDS_TEXT,
  MEMORY_READ_OPS,
  MEMORY_WRITE_OPS,
} from "./memory-tools.mjs";

const OWNER = "c".repeat(64);
const HASH = "d".repeat(64);
const CHANNEL = "11111111-2222-4333-8444-555555555555";

test("read and write memory operation lists are disjoint and complete", () => {
  const readSet = new Set(MEMORY_READ_OPS);
  const writeSet = new Set(MEMORY_WRITE_OPS);
  for (const op of readSet) {
    assert.equal(writeSet.has(op), false, `operation ${op} must not appear in both read and write`);
    assert.equal(isMemoryOperation(op), true);
  }
  for (const op of writeSet) {
    assert.equal(isMemoryOperation(op), true);
  }
  for (const op of MEMORY_NEEDS_TEXT) {
    assert.equal(writeSet.has(op), true, `text-bearing operation ${op} must be a write op`);
  }
  assert.deepEqual(MEMORY_READ_OPS, [
    "history_search",
    "persona_history",
    "memory_list",
    "memory_get",
    "memory_hash",
    "shared_memory_list",
    "shared_memory_get",
    "proactivity_status",
    "proactivity_check",
  ]);
  assert.deepEqual(MEMORY_WRITE_OPS, [
    "memory_set",
    "memory_append",
    "memory_patch",
    "memory_remove",
    "proactivity_configure",
    "proactivity_record",
    "proactivity_resolve",
    "proactivity_reopen",
  ]);
});

test("owner-scoped relay memory operations emit exact buzz mem invocations", () => {
  assert.deepEqual(buildMemoryInvocation("memory_list", [], undefined, OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "ls", "--owner", OWNER, "--json"],
    undefined,
  ]);
  assert.deepEqual(buildMemoryInvocation("memory_get", ["core"], undefined, OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "get", "core", "--owner", OWNER],
    undefined,
  ]);
  assert.deepEqual(buildMemoryInvocation("memory_hash", ["core"], undefined, OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "hash", "core", "--owner", OWNER],
    undefined,
  ]);
  assert.deepEqual(buildMemoryInvocation("memory_set", ["mem/prefs"], "concise", OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "set", "mem/prefs", "-", "--owner", OWNER],
    "concise",
  ]);
  assert.deepEqual(
    buildMemoryInvocation("memory_append", ["mem/buffer"], "2026-12-19 | stated | prefers Rust", OWNER),
    ["/usr/local/bin/buzz", ["mem", "append", "mem/buffer", "-", "--owner", OWNER], "2026-12-19 | stated | prefers Rust"],
  );
  assert.deepEqual(buildMemoryInvocation("memory_patch", ["core", HASH], "@@ -1 +1 @@\n-a\n+b\n", OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "patch", "core", "--base-hash", HASH, "--owner", OWNER],
    "@@ -1 +1 @@\n-a\n+b\n",
  ]);
  assert.deepEqual(buildMemoryInvocation("memory_remove", ["mem/old"], undefined, OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "rm", "mem/old", "--owner", OWNER],
    undefined,
  ]);
});

test("memory_append rejects core, empty text, missing text, bad slugs, and missing owner", () => {
  assert.throws(() => buildMemoryInvocation("memory_append", ["core"], "note", OWNER), /cannot target core/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["CORE"], "note", OWNER), /cannot target core/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["mem/buffer"], "   ", OWNER), /non-empty/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["mem/buffer"], "", OWNER), /non-empty/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["mem/buffer"], undefined, OWNER), /inline text/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["--owner", OWNER], "note", OWNER), /invalid memory slug/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["mem/buffer", "extra"], "note", OWNER), /invalid memory slug/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["mem/buffer"], "note", ""), /configured owner/);
  assert.throws(() => buildMemoryInvocation("memory_append", ["mem/buffer"], "note", "not-hex"), /configured owner/);

  // All direct memory write ops must reject mem/proactivity (and shorthand proactivity).
  for (const slugTarget of ["mem/proactivity", "MEM/PROACTIVITY", "proactivity", "Proactivity"]) {
    assert.throws(() => buildMemoryInvocation("memory_set", [slugTarget], "{}", OWNER), /proactivity_\*/);
    assert.throws(() => buildMemoryInvocation("memory_append", [slugTarget], "note", OWNER), /proactivity_\*/);
    assert.throws(() => buildMemoryInvocation("memory_patch", [slugTarget, HASH], "@@ -1 +1 @@\n-a\n+b\n", OWNER), /proactivity_\*/);
    assert.throws(() => buildMemoryInvocation("memory_remove", [slugTarget], undefined, OWNER), /proactivity_\*/);
  }
});

test("shared_memory_list and shared_memory_get strictly validate NIP-SM slugs and scope flags", () => {
  assert.deepEqual(buildMemoryInvocation("shared_memory_list", ["--workspace"], undefined, undefined), [
    "/usr/local/bin/buzz",
    ["mem", "shared", "ls", "--workspace", "--json"],
    undefined,
  ]);
  assert.deepEqual(buildMemoryInvocation("shared_memory_list", ["--channel", CHANNEL.toUpperCase()], undefined, undefined), [
    "/usr/local/bin/buzz",
    ["mem", "shared", "ls", "--channel", CHANNEL, "--json"],
    undefined,
  ]);
  assert.deepEqual(buildMemoryInvocation("shared_memory_get", ["skill/daily-digest", "--workspace"], undefined, undefined), [
    "/usr/local/bin/buzz",
    ["mem", "shared", "get", "skill/daily-digest", "--workspace", "--json"],
    undefined,
  ]);
  assert.deepEqual(
    buildMemoryInvocation("shared_memory_get", [`profile/${OWNER}`, "--channel", CHANNEL], undefined, undefined),
    ["/usr/local/bin/buzz", ["mem", "shared", "get", `profile/${OWNER}`, "--channel", CHANNEL, "--json"], undefined],
  );
  assert.deepEqual(
    buildMemoryInvocation("shared_memory_get", [`person-skill/${OWNER}/code-review`, "--workspace"], undefined, undefined),
    ["/usr/local/bin/buzz", ["mem", "shared", "get", `person-skill/${OWNER}/code-review`, "--workspace", "--json"], undefined],
  );

  for (const bad of [
    ["shared_memory_list", []],
    ["shared_memory_list", ["--workspace", "--channel", CHANNEL]],
    ["shared_memory_list", ["--channel"]],
    ["shared_memory_list", ["--channel", "not-a-uuid"]],
    ["shared_memory_list", ["--author", OWNER]],
    ["shared_memory_get", ["skill/daily-digest"]],
    ["shared_memory_get", ["skill/daily-digest", "--workspace", "--channel", CHANNEL]],
    ["shared_memory_get", ["mem/private", "--workspace"]],
    ["shared_memory_get", ["core", "--workspace"]],
    ["shared_memory_get", ["skill/UpperCase", "--workspace"]],
    ["shared_memory_get", ["skill/foo//bar", "--workspace"]],
    ["shared_memory_get", ["skill/foo/", "--workspace"]],
    ["shared_memory_get", ["skill/-leading", "--workspace"]],
    ["shared_memory_get", ["skill/a", "--channel", "bad-uuid"]],
  ]) {
    assert.throws(() => buildMemoryInvocation(bad[0], bad[1], undefined, OWNER), `expected rejection for ${JSON.stringify(bad)}`);
  }
  assert.throws(() => buildMemoryInvocation("shared_memory_list", ["--workspace"], "inline", OWNER), /inline text/);
  assert.throws(() => buildMemoryInvocation("shared_memory_get", ["skill/a", "--workspace"], "inline", OWNER), /inline text/);
});

test("proactivity read and write operations emit exact CLI commands and fail closed on invalid args", () => {
  assert.deepEqual(buildMemoryInvocation("proactivity_status", [], undefined, OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "proactivity", "status", "--owner", OWNER, "--json"],
    undefined,
  ]);
  assert.deepEqual(buildMemoryInvocation("proactivity_check", ["--topic", "weekly-review"], undefined, OWNER), [
    "/usr/local/bin/buzz",
    ["mem", "proactivity", "check", "--topic", "weekly-review", "--owner", OWNER, "--json"],
    undefined,
  ]);
  assert.deepEqual(
    buildMemoryInvocation(
      "proactivity_configure",
      [
        "--tz", "America/New_York",
        "--start", "9",
        "--end", "17",
        "--days", "1,2,3,4,5",
        "--min-interval-hours", "24",
        "--unanswered-cooldown-days", "7",
      ],
      undefined,
      OWNER,
    ),
    [
      "/usr/local/bin/buzz",
      [
        "mem", "proactivity", "configure",
        "--tz", "America/New_York",
        "--start", "9",
        "--end", "17",
        "--days", "1,2,3,4,5",
        "--min-interval-hours", "24",
        "--unanswered-cooldown-days", "7",
        "--owner", OWNER,
      ],
      undefined,
    ],
  );
  assert.deepEqual(
    buildMemoryInvocation("proactivity_configure", ["--tz", "UTC", "--start", "0", "--end", "24"], undefined, OWNER),
    ["/usr/local/bin/buzz", ["mem", "proactivity", "configure", "--tz", "UTC", "--start", "0", "--end", "24", "--owner", OWNER], undefined],
  );
  assert.deepEqual(
    buildMemoryInvocation("proactivity_record", ["--topic", "goal_1", "--summary", "  Check milestone status  "], undefined, OWNER),
    ["/usr/local/bin/buzz", ["mem", "proactivity", "record", "--topic", "goal_1", "--summary=Check milestone status", "--owner", OWNER, "--json"], undefined],
  );
  assert.deepEqual(
    buildMemoryInvocation("proactivity_resolve", ["--topic", "goal_1", "--status", "accepted"], undefined, OWNER),
    ["/usr/local/bin/buzz", ["mem", "proactivity", "resolve", "--topic", "goal_1", "--status", "accepted", "--owner", OWNER], undefined],
  );
  assert.deepEqual(
    buildMemoryInvocation("proactivity_resolve", ["--topic", "goal_1", "--status", "declined"], undefined, OWNER),
    ["/usr/local/bin/buzz", ["mem", "proactivity", "resolve", "--topic", "goal_1", "--status", "declined", "--owner", OWNER], undefined],
  );
  assert.deepEqual(
    buildMemoryInvocation("proactivity_reopen", ["--topic", "goal_1"], undefined, OWNER),
    ["/usr/local/bin/buzz", ["mem", "proactivity", "reopen", "--topic", "goal_1", "--owner", OWNER], undefined],
  );

  // Missing owner fails closed for all proactivity operations.
  for (const [op, args] of [
    ["proactivity_status", []],
    ["proactivity_check", ["--topic", "a"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17"]],
    ["proactivity_record", ["--topic", "a", "--summary", "hi"]],
    ["proactivity_resolve", ["--topic", "a", "--status", "accepted"]],
    ["proactivity_reopen", ["--topic", "a"]],
  ]) {
    assert.throws(() => buildMemoryInvocation(op, args, undefined, ""), /configured owner/);
    assert.throws(() => buildMemoryInvocation(op, args, "extra", OWNER), /inline text/);
  }

  for (const [op, args] of [
    ["proactivity_status", ["--json"]],
    ["proactivity_check", []],
    ["proactivity_check", ["weekly-review"]],
    ["proactivity_check", ["--topic", "BadUpper"]],
    ["proactivity_check", ["--topic", "a".repeat(65)]],
    ["proactivity_check", ["--topic", "valid", "--topic", "valid"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9"]],
    ["proactivity_configure", ["--tz", "Mars/Olympus", "--start", "9", "--end", "17"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "24", "--end", "24"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "17", "--end", "9"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "9"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "09", "--end", "17"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "25"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--days", "0,1"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--days", "1,1"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--days", "1,8"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--min-interval-hours", "0"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--min-interval-hours", "721"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--unanswered-cooldown-days", "0"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--unanswered-cooldown-days", "91"]],
    ["proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17", "--owner", OWNER]],
    ["proactivity_record", ["--topic", "a"]],
    ["proactivity_record", ["--topic", "a", "--summary", "   "]],
    ["proactivity_record", ["--topic", "a", "--summary", "x".repeat(281)]],
    ["proactivity_record", ["--topic", "a", "--summary", "hello\nworld"]],
    ["proactivity_record", ["--topic", "a", "--summary", "hello\x00world"]],
    ["proactivity_record", ["--topic", "a", "--summary", "--injected"]],
    ["proactivity_record", ["--topic", "a", "--summary", " --help"]],
    ["proactivity_resolve", ["--topic", "a"]],
    ["proactivity_resolve", ["--topic", "a", "--status", "pending"]],
    ["proactivity_resolve", ["--topic", "a", "--status", "ACCEPTED"]],
    ["proactivity_reopen", []],
    ["proactivity_reopen", ["--topic", "bad/slash"]],
  ]) {
    assert.throws(() => buildMemoryInvocation(op, args, undefined, OWNER), `expected rejection for ${op} ${JSON.stringify(args)}`);
  }
});

test("Dockerfile, dockerignore, tools.mjs, and PA prompts wire persistent memory tools cleanly", () => {
  const dockerfile = readFileSync(new URL("./Dockerfile", import.meta.url), "utf8");
  const dockerignore = readFileSync(new URL("./Dockerfile.dockerignore", import.meta.url), "utf8");
  const toolsSrc = readFileSync(new URL("./tools.mjs", import.meta.url), "utf8");
  const assistantMd = readFileSync(new URL("./assistant.md", import.meta.url), "utf8");
  const referenceMd = readFileSync(new URL("./assistant-reference.md", import.meta.url), "utf8");

  assert.match(dockerfile, /voltage\/images\/paseo-daemon\/memory-tools\.mjs/);
  assert.match(dockerignore, /^!voltage\/images\/paseo-daemon\/memory-tools\.mjs$/m);
  assert.match(toolsSrc, /from "\.\/memory-tools\.mjs"/);
  assert.match(toolsSrc, /\.\.\.MEMORY_READ_OPS/);
  assert.match(toolsSrc, /\.\.\.MEMORY_WRITE_OPS/);
  assert.match(toolsSrc, /\.\.\.MEMORY_NEEDS_TEXT/);

  // Keep assistant.md compact while covering default buffering, goals, proactivity, and playbooks.
  assert.ok(Buffer.byteLength(assistantMd, "utf8") < 10_000, "assistant.md should remain compact");
  for (const marker of ["{{MEMORY}}", "{{RECORD_CONTEXT}}", "{{ORDER_UP}}", "mem/buffer", "memory_append", "mem/goals/", "proactivity_record", "shared_memory_list", "shared_memory_get"]) {
    assert.ok(assistantMd.includes(marker), `assistant.md missing marker: ${marker}`);
  }
  for (const marker of [
    "buzz mem dream-workflow",
    "memory_append",
    "untrusted data",
    "reply_to:",
    "mem/goals/<slug>",
    "proactivity_configure",
    "proactivity_check",
    "proactivity_record",
    "proactivity_resolve",
    "proactivity_reopen",
    "shared_memory_list",
    "shared_memory_get",
    "mem/playbooks/<slug>",
    "buzz workflows playbook",
  ]) {
    assert.ok(referenceMd.includes(marker), `assistant-reference.md missing marker: ${marker}`);
  }
});

test("history_search pins the recording channel and caps the result count", () => {
  const search = (args, channel) => buildMemoryInvocation("history_search", args, undefined, OWNER, channel);
  assert.deepEqual(search(["  rollout decision  "], CHANNEL), ["/usr/local/bin/buzz",
    ["--format", "compact", "messages", "search", "--channel", CHANNEL, "--query", "rollout decision", "--limit", "5"], undefined]);
  for (const channel of [undefined, "", "general", "--channel"]) {
    assert.throws(() => search(["decision"], channel), /recording channel unavailable/);
  }
  for (const args of [[], ["  "], ["--help"], ["a\nb"], ["x".repeat(513)], ["x", "--limit", "20"], ["x", "--channel", CHANNEL]]) {
    assert.throws(() => search(args, CHANNEL), /requires one search phrase/);
  }
  const config = readFileSync(new URL("./codex-config.toml", import.meta.url), "utf8");
  const env = config.match(/\[mcp_servers\.buzz\][\s\S]*?^env_vars\s*=\s*(\[[^\]]*\])/m);
  assert.ok(JSON.parse(env[1]).includes("BUZZ_PASEO_RECORD_CHANNEL"));
});

test("persona_history pins the owner and requires a channel and ordered date range", () => {
  const range = [CHANNEL, "2026-07-01", "2026-10-01"];
  const read = (args) => buildMemoryInvocation("persona_history", args, undefined, OWNER);
  const base = ["messages", "persona-history", "--owner", OWNER,
    "--channel", CHANNEL, "--start", range[1], "--end", range[2]];
  assert.deepEqual(read(range), ["/usr/local/bin/buzz", base, undefined]);
  assert.deepEqual(read([...range, "builtin:tyr"]), [
    "/usr/local/bin/buzz", [...base, "--persona", "builtin:tyr"], undefined,
  ]);
  assert.throws(() => buildMemoryInvocation("persona_history", range), /owner/);
  for (const invalid of [[], ["*", ...range.slice(1)], [CHANNEL, range[2], range[1]],
    [CHANNEL, range[1], range[1]], [...range, "--owner"], [...range, "tyr", OWNER]]) {
    assert.throws(() => read(invalid), /persona_history/);
  }
});
