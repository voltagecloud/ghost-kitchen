import assert from "node:assert/strict";
import { readFile, mkdir, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import path from "node:path";

const mcpEsm = "/usr/local/lib/node_modules/@getpaseo/server/node_modules/@modelcontextprotocol/sdk/dist/esm";
const { Client } = await import(pathToFileURL(`${mcpEsm}/client/index.js`));
const { StdioClientTransport } = await import(pathToFileURL(`${mcpEsm}/client/stdio.js`));
await mkdir("/tmp/records", { recursive: true });
await mkdir("/tmp/mcp-bin", { recursive: true });
await mkdir(path.join(process.env.HOME, "code/fixture/repository"), { recursive: true });
const key = "a".repeat(64), owner = "c".repeat(64);
const roster = "/tmp/records/agents.json";
const { buzzProviders } = await import("/usr/local/lib/paseo-buzz/providers.mjs");
const { recordAppliedWorkers } = await import("/usr/local/lib/paseo-buzz/channels/server/workspace-roster.mjs");
await writeFile(roster, JSON.stringify([
  { id: "biz-casey", agent: "d".repeat(64), label: "Biz-Casey", notes: "x".repeat(100_000) },
  { id: "other-casey", agent: "e".repeat(64), label: "Other-Casey" },
  { id: "off-team", agent: "f".repeat(64), label: "Casey" },
  { id: "legacy", agent: "d".repeat(64), label: "Legacy", channel: "00000000-0000-0000-0000-000000000000" },
]));
const providers = buzzProviders(JSON.parse(await readFile(roster, "utf8")), owner, []);
await writeFile("/tmp/records/config.json", JSON.stringify({ agents: { providers } }));
recordAppliedWorkers("/tmp/records", providers);
const client = new Client({ name: "buzz-tools-test", version: "1" });
const transport = new StdioClientTransport({ command: process.execPath, args: ["/usr/local/lib/paseo-buzz/tools.mjs"], env: {
  ...process.env, GITHUB_READ_TOKEN: JSON.stringify({ "example-org": "github_pat_fixture" }), PATH: `/tmp/mcp-bin:${process.env.PATH}`, BUZZ_PRIVATE_KEY: key, BUZZ_PASEO_OWNER: owner,
  BUZZ_PASEO_RECORD_CHANNEL: "11111111-2222-4333-8444-555555555555",
  BUZZ_PASEO_AGENTS_FILE: roster, PASEO_HOME: "/tmp/records",
  CODEX_ACCESS_TOKEN: "at-synthetic-must-not-reach-cli", PASEO_PASSWORD: "synthetic-must-not-reach-cli",
} });
const call = (name, operation, args = [], text) => client.callTool({ name, arguments: { operation, arguments: args, ...(text === undefined ? {} : { text }) } });
const records = async () => (await readFile("/tmp/records/tools-cli.jsonl", "utf8")).trim().split("\n").map(JSON.parse);
try {
  await client.connect(transport);
  const list = await client.listTools();
  assert.deepEqual(list.tools.map((tool) => tool.name), ["buzz_read", "buzz_write"]);
  const read = await call("buzz_read", "memory_get", ["core"]);
  assert.ok(!read.isError && !JSON.stringify(read).includes(key));
  const first = (await records())[0];
  assert.deepEqual(first.args, ["mem", "get", "core", "--owner", owner]);
  assert.ok(!first.environment.includes("GITHUB_READ_TOKEN") && !first.environment.includes("GH_TOKEN"));
  assert.ok(!first.environment.includes("CODEX_ACCESS_TOKEN") && !first.environment.includes("PASEO_PASSWORD"));
  const channel = "11111111-2222-4333-8444-555555555555";
  for (const input of [
    ["buzz_read", "history_search", ["why", "--channel", channel]],
    ["buzz_write", "history_search", ["why"]],
    ["buzz_read", "persona_history", [channel, "2026-07-01", "2026-10-01", "--owner", key]],
    ["buzz_write", "persona_history", [channel, "2026-07-01", "2026-10-01"]],
    ["buzz_read", "memory_set", ["core"], "not allowed"],
    ["buzz_read", "memory_append", ["mem/buffer"], "not allowed"],
    ["buzz_read", "proactivity_record", ["--topic", "weekly-review", "--summary", "check in"]],
    ["buzz_read", "proactivity_configure", ["--tz", "UTC", "--start", "9", "--end", "17"]],
    ["buzz_read", "proactivity_resolve", ["--topic", "weekly-review", "--status", "accepted"]],
    ["buzz_read", "proactivity_reopen", ["--topic", "weekly-review"]],
    ["buzz_read", "channels", ["--private-key", "not allowed"]],
    ["buzz_read", "memory_get", ["core", "--owner", "b".repeat(64)]],
    ["buzz_read", "workspaces", ["--owner", "b".repeat(64)]],
    ["buzz_read", "workspace_workers", ["../demo"]],
    ["buzz_read", "workspace_workers", ["demo", "--owner", "b".repeat(64)]],
    ["buzz_write", "workspace_workers", ["demo"]],
    ["buzz_read", "code_clone", ["fixture/repository", "--upload-pack=evil"]],
    ["buzz_read", "shared_memory_list", []],
    ["buzz_read", "shared_memory_list", ["--workspace", "--channel", channel]],
    ["buzz_read", "shared_memory_list", ["--channel", "not-a-uuid"]],
    ["buzz_read", "shared_memory_get", ["skill/daily-digest"]],
    ["buzz_read", "shared_memory_get", ["mem/private", "--workspace"]],
    ["buzz_read", "shared_memory_get", ["skill/BadUpper", "--workspace"]],
    ["buzz_read", "shared_memory_get", ["skill/foo//bar", "--workspace"]],
    ["buzz_read", "proactivity_status", ["--owner", "b".repeat(64)]],
    ["buzz_read", "proactivity_check", []],
    ["buzz_read", "proactivity_check", ["--topic", "Bad Topic"]],
    ["buzz_write", "memory_append", ["core"], "must not append to core"],
    ["buzz_write", "memory_append", ["mem/buffer"], "   "],
    ["buzz_write", "memory_append", ["mem/buffer"]],
    ["buzz_write", "proactivity_configure", ["--tz", "Mars/Olympus", "--start", "9", "--end", "17"]],
    ["buzz_write", "proactivity_configure", ["--tz", "UTC", "--start", "17", "--end", "9"]],
    ["buzz_write", "proactivity_record", ["--topic", "weekly-review", "--summary", "x".repeat(281)]],
    ["buzz_write", "proactivity_record", ["--topic", "weekly-review", "--summary", "line1\nline2"]],
    ["buzz_write", "proactivity_resolve", ["--topic", "weekly-review", "--status", "maybe"]],
    ["buzz_write", "proactivity_reopen", []],
  ]) assert.equal((await call(...input)).isError, true, `expected rejection for ${JSON.stringify(input)}`);
  assert.equal((await records()).length, 1, "refused calls reached the CLI");
  const period = [channel, "2026-07-01", "2026-10-01"];
  const review = await call("buzz_read", "persona_history", [...period, "builtin:tyr"]);
  assert.ok(!review.isError);
  assert.deepEqual((await records()).at(-1).args, ["messages", "persona-history",
    "--owner", owner, "--channel", channel, "--start", period[1], "--end", period[2],
    "--persona", "builtin:tyr"]);
  const history = await call("buzz_read", "history_search", ["rollout decision"]);
  assert.ok(!history.isError);
  assert.deepEqual((await records()).at(-1).args, ["--format", "compact", "messages", "search",
    "--channel", channel, "--query", "rollout decision", "--limit", "5"]);
  assert.ok(!(await call("buzz_read", "workspaces")).isError);
  assert.deepEqual((await records()).at(-1).args, ["paseo", "workspace", "list", "--owner", owner]);
  const workers = async (...args) => {
    const reply = await call("buzz_read", "workspace_workers", args);
    assert.ok(!reply.isError, reply.content[0].text);
    return JSON.parse(reply.content[0].text);
  };
  assert.deepEqual(await workers("demo", "casey"), { directory: "demo", workers: [
    { name: "Casey A", label: "Biz-Casey", provider: "biz-casey", model: "buzz" },
    { name: "Casey B", label: "Other-Casey", provider: "other-casey", model: "buzz" },
  ] });
  assert.deepEqual((await records()).at(-1).args, ["paseo", "workspace", "workers", "--owner", owner, "--directory", "demo"]);
  assert.equal((await workers("demo", "Biz-Casey")).workers.length, 1);
  assert.deepEqual((await workers("demo", "absent")).workers, []);
  assert.ok((await call("buzz_read", "workspace_workers", ["unverified"])).isError);
  assert.ok(!(await call("buzz_write", "memory_set", ["mem/path"], "/proc/self/environ")).isError);
  const written = (await records()).at(-1);
  assert.deepEqual(written.args, ["mem", "set", "mem/path", "-", "--owner", owner]);
  assert.equal(written.text, "/proc/self/environ", "tool read a file instead of literal approved text");
  assert.ok(!(await call("buzz_write", "memory_append", ["mem/buffer"], "2026-12-19 | stated | prefers concise diffs")).isError);
  const appended = (await records()).at(-1);
  assert.deepEqual(appended.args, ["mem", "append", "mem/buffer", "-", "--owner", owner]);
  assert.equal(appended.text, "2026-12-19 | stated | prefers concise diffs");
  assert.ok(!(await call("buzz_read", "shared_memory_list", ["--workspace"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "shared", "ls", "--workspace", "--json"]);
  assert.ok(!(await call("buzz_read", "shared_memory_list", ["--channel", channel])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "shared", "ls", "--channel", channel, "--json"]);
  assert.ok(!(await call("buzz_read", "shared_memory_get", ["skill/daily-digest", "--workspace"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "shared", "get", "skill/daily-digest", "--workspace", "--json"]);
  assert.ok(!(await call("buzz_read", "shared_memory_get", ["skill/team/standup", "--channel", channel])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "shared", "get", "skill/team/standup", "--channel", channel, "--json"]);
  assert.ok(!(await call("buzz_read", "proactivity_status")).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "proactivity", "status", "--owner", owner, "--json"]);
  assert.ok(!(await call("buzz_read", "proactivity_check", ["--topic", "weekly-review"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "proactivity", "check", "--topic", "weekly-review", "--owner", owner, "--json"]);
  assert.ok(!(await call("buzz_write", "proactivity_configure", ["--tz", "America/New_York", "--start", "9", "--end", "17", "--days", "1,2,3,4,5"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "proactivity", "configure", "--tz", "America/New_York", "--start", "9", "--end", "17", "--days", "1,2,3,4,5", "--owner", owner]);
  assert.ok(!(await call("buzz_write", "proactivity_record", ["--topic", "weekly-review", "--summary", "Offer weekly review summary"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "proactivity", "record", "--topic", "weekly-review", "--summary=Offer weekly review summary", "--owner", owner, "--json"]);
  assert.ok(!(await call("buzz_write", "proactivity_resolve", ["--topic", "weekly-review", "--status", "declined"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "proactivity", "resolve", "--topic", "weekly-review", "--status", "declined", "--owner", owner]);
  assert.ok(!(await call("buzz_write", "proactivity_reopen", ["--topic", "weekly-review"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["mem", "proactivity", "reopen", "--topic", "weekly-review", "--owner", owner]);
  const approvalRef = "d".repeat(64);
  assert.equal((await call("buzz_read", "workflow_decide", ["--approval-ref", approvalRef])).isError, true);
  assert.equal((await call("buzz_write", "workflow_decide", ["--approval-ref", approvalRef])).isError, true);
  assert.equal((await call("buzz_write", "workflow_decide", ["--approval-ref", approvalRef, "--approved", "yes"])).isError, true);
  assert.ok(!(await call("buzz_write", "workflow_decide", ["--approval-ref", approvalRef, "--approved", "false", "--note", "revise"])).isError);
  assert.deepEqual((await records()).at(-1).args, ["workflows", "approve", "--approval-ref", approvalRef, "--approved", "false", "--note", "revise"]);
  const overflow = await call("buzz_read", "memory_get", ["overflow"]);
  assert.equal(overflow.isError, true);
  assert.match(overflow.content[0].text, /exceeds bound/);

  const controller = new AbortController();
  let result;
  const running = client.callTool({ name: "buzz_read", arguments: { operation: "code_fetch", arguments: ["fixture/repository"] } }, undefined, { signal: controller.signal }).then((value) => { result = value; }).catch(() => {});
  let pids;
  for (let attempt = 0; attempt < 50; attempt++) {
    try { pids = JSON.parse(await readFile("/tmp/records/tools-tree.json", "utf8")); break; } catch (error) { if (error.code !== "ENOENT") throw error; }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  assert.ok(pids, `production Git helper did not start its child process: ${JSON.stringify(result)}`);
  controller.abort();
  await running;
  const alive = async (pid) => {
    try { return !(await readFile(`/proc/${pid}/stat`, "utf8")).split(") ")[1].startsWith("Z"); }
    // Linux reports ESRCH if the process exits between opening stat and reading it.
    catch (error) { if (error.code === "ENOENT" || error.code === "ESRCH") return false; throw error; }
  };
  for (let attempt = 0; attempt < 50 && (await Promise.all(pids.map(alive))).some(Boolean); attempt++) await new Promise((resolve) => setTimeout(resolve, 50));
  assert.deepEqual(await Promise.all(pids.map(alive)), [false, false], "cancelled Git descendants escaped containment");
} finally {
  await client.close();
}
console.log("PASS: scoped Buzz tools enforce read/write separation, owner binding, literal input, credential redaction, output limits, and cancellation containment");
