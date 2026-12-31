import assert from "node:assert/strict";
import http from "node:http";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";

const mcpEsm = "/usr/local/lib/node_modules/@getpaseo/server/node_modules/@modelcontextprotocol/sdk/dist/esm";
const { Client } = await import(pathToFileURL(`${mcpEsm}/client/index.js`));
const { StdioClientTransport } = await import(pathToFileURL(`${mcpEsm}/client/stdio.js`));

const key = "a".repeat(64);
const owner = "c".repeat(64);
const apiToken = "order-up-secret-token-test";
const originContext = "eyJ2IjoxLCJvd25lciI6InRlZTh6Iiwic2VydmVyX2lkIjoic3J2X3Rlc3QiLCJhZ2VudF9pZCI6IjExMTExMTExLTExMTEtNDExMS04MTExLTExMTExMTExMTExMSJ9";
const originProof = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const requests = [];
let cluster = { configured: true, snapshot: { sandboxes: [{ lifecycle: "ended" }] } };

const runId = "22222222-2222-4222-8222-222222222222";
const agentId = "11111111-1111-4111-8111-111111111111";
function waiting(id) {
  return {
    run_id: id, title: "Task " + id, stage: "needs_you", attempt: 1,
    binding: { parent_unavailable: false, owner: "tee8z", conversation_agent_id: agentId, paseo_server_id: "srv_test", run_id: id },
    pending_question: { status: "pending", run_id: id, attempt: 1, question_id: "q-1", prompt: "Use strict mode?" },
  };
}
let runs = [waiting(runId)];
let detailStatus = 200;
let replyStatus = 200;
let snapshotStatus = 200;
const pendingRelease = { run: runId, approver: "tee8z", publication: "pending", deployment: "pending",
  verification: "pending", step: "workflow guard", recovery: "Require reviewed expected_sha gate",
  workflows: [], prs: [], private_log: "must not pass through" };
let releaseStatus = pendingRelease;
const updatedHead = "e".repeat(40);
let updateBranchMock = (body) => ({
  status: 200,
  body: JSON.stringify({
    ok: true,
    action: "update_branch",
    status: "updated",
    run_id: body.run_id,
    confirmed: true,
    changed: true,
    head: updatedHead,
    previous_head: body.head,
    new_head: updatedHead,
    is_draft: true,
    requires_fresh_ci: true,
    requires_fresh_review: true,
    approvals_invalidated: true,
    private_note: "must not pass through",
  }),
});
const mockServer = http.createServer((req, res) => {
  const chunks = [];
  req.on("data", (chunk) => chunks.push(chunk));
  req.on("end", () => {
    const rawBody = Buffer.concat(chunks).toString("utf8");
    let body = null;
    if (rawBody) {
      try { body = JSON.parse(rawBody); } catch { body = rawBody; }
    }
    requests.push({
      method: req.method,
      url: req.url,
      localHeader: req.headers["x-order-up-local"],
      tokenHeader: req.headers["x-order-up-token"],
      originContextHeader: req.headers["x-order-up-origin-context"],
      originProofHeader: req.headers["x-order-up-origin-proof"],
      submissionIdHeader: req.headers["x-order-up-submission-id"],
      body,
    });
    if (req.method === "GET" && req.url === "/api/v1/runs/22222222-2222-4222-8222-222222222222") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ run: { id: req.url.split("/").at(-1), head: "b".repeat(40), instructions: "private" } }));
      return;
    }
    if (req.method === "GET" && req.url === "/api/v1/runs/33333333-3333-4333-8333-333333333333") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ run: { id: "22222222-2222-4222-8222-222222222222" } }));
      return;
    }
    if (req.url === `/api/v1/paseo/threads/runs?server_id=srv_test&conversation_agent_id=${agentId}&limit=200`) {
      res.end(JSON.stringify({ runs }));
      return;
    }
    if (req.url === `/api/v1/runs/${runId}/shares`) {
      runs[0].shares = [{ ...body, conversation_agent_id: agentId, run_id: runId, options: [], created: new Date().toISOString() }];
      res.end(JSON.stringify(runs[0].shares[0]));
      return;
    }
    if (req.url === `/api/v1/runs/${runId}/reply` && body.item_id) {
      res.end(JSON.stringify({ ...runs[0].shares[0], answer: body.answer }));
      return;
    }
    if (req.url.startsWith(`/api/v1/paseo/threads/runs/${runId}?`)) {
      res.writeHead(detailStatus);
      res.end(JSON.stringify(runs[0]));
      return;
    }
    if (req.url === `/api/v1/releases/ghost-kitchen/staging/${runId}`) {
      if (releaseStatus === null) res.writeHead(204);
      res.end(JSON.stringify(releaseStatus));
      return;
    }
    if (req.url === "/api/v1/rpc" && body.action === "snapshot") {
      res.writeHead(snapshotStatus);
      res.end(JSON.stringify({ issues: ["private"], runs: ["x".repeat(700 * 1024)], targets: [
        { id: "demo", repository: "org/demo", branch: "main", deployment: "private" },
        { id: "ou-7-abc", repository: "org/Found", branch: "master" },
        { id: "twin-a", repository: "org/twin", branch: "main" }, { id: "twin-b", repository: "org/twin", branch: "main" },
      ] }));
      return;
    }
    if (req.url === "/api/v1/summary") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: true, leaked_token_must_be_redacted: apiToken }));
      return;
    }
    if (req.url === "/api/v1/cluster") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify(cluster));
      return;
    }
    if (req.url === "/api/v1/tests") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ tests: [] }));
      return;
    }
    if (req.url === "/api/v1/digest?hours=48") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ window_hours: 48 }));
      return;
    }
    if (req.url === "/api/v1/fleet/digest?hours=24" || req.url === "/api/v1/fleet/digest?hours=72") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({
        observed_at: "2026-12-12T12:00:00+00:00",
        window_hours: req.url.endsWith("72") ? 72 : 24,
        digest: {
          items: [
            { source: "alice", run_id: "r1", repository: "org/alpha", stage: "coding", active: true, needs_you: false, title: `Work ${apiToken}` },
            { source: "bob", run_id: "r2", repository: "org/beta", stage: "merged", active: false, needs_you: false, title: "Done" },
          ],
        },
        land_queue: [
          { source: "alice", repository: "org/alpha", pr_number: 10, state: "verifying" },
          { source: "bob", repository: "org/beta", pr_number: 20, state: "merged" },
        ],
        test_health: {
          window_days: 14,
          tests: [
            { repository: "org/alpha", test_name: "t_flake", health_status: "flaky" },
            { repository: "org/beta", test_name: "t_broken", health_status: "broken" },
          ],
        },
        replicas: [{ dev_id: "alice", health: "healthy", lag_secs: 2 }],
      }));
      return;
    }
    if (req.url === "/api/v1/fleet/analytics?window=7d&repo=org%2Falpha&dev=alice") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ window: "7d", throughput: { merged: 3 } }));
      return;
    }
    if (req.method === "POST" && req.url === "/api/v1/runs") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ run_id: "11111111-1111-4111-8111-111111111111", leaked_proof: originProof }));
      return;
    }
    if (req.method === "POST" && req.url === "/api/v1/runs/attach") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ attached: true }));
      return;
    }
    if (req.method === "POST" && req.url === "/api/v1/runs/22222222-2222-4222-8222-222222222222/reply") {
      if (replyStatus === 409) {
        res.writeHead(409);
        res.end("Question superseded");
        return;
      }
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: true, release_approval: false, question_id: body?.question_id }));
      return;
    }
    if (req.method === "POST" && req.url === "/api/v1/rpc") {
      if (body?.action === "close_pr") {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({
          ...body, pr_url: "https://github.com/org/demo/pull/7", branch: "order-up/demo",
          ok: true, confirmed: true, status: "closed", changed: true, merged: false,
        }));
        return;
      }
      if (body?.action === "update_branch") {
        const reply = updateBranchMock(body);
        res.writeHead(reply.status, { "Content-Type": "application/json" });
        res.end(reply.body);
        return;
      }
      if (body?.head === "d".repeat(40)) {
        res.writeHead(400, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ error: "Unknown inbox action: " + body.action, token: apiToken }));
        return;
      }
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: true, action: body?.action }));
      return;
    }
    if (req.method === "POST" && req.url === "/api/v1/cluster/sandboxes/sb-1/stop") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: true, sandbox: "sb-1" }));
      return;
    }
    if (req.method === "POST" && req.url === "/api/v1/cluster/workers/spawn") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ claim_name: "worker-t1" }));
      return;
    }
    if (req.method === "POST" && req.url === "/api/v1/cluster/workers/worker-t1/cancel") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: true, claim: "worker-t1" }));
      return;
    }
    res.writeHead(404, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: `unexpected ${req.method} ${req.url}` }));
  });
});

await new Promise((resolve) => mockServer.listen(0, "127.0.0.1", resolve));
const { port } = mockServer.address();
const baseUrl = `http://127.0.0.1:${port}`;

async function withClient(extraEnv, fn) {
  const client = new Client({ name: "order-up-tools-test", version: "1" });
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: ["/usr/local/lib/paseo-buzz/tools.mjs"],
    env: {
      ...process.env,
      BUZZ_PRIVATE_KEY: key,
      BUZZ_PASEO_OWNER: owner,
      ...extraEnv,
    },
  });
  try {
    await client.connect(transport);
    await fn(client);
  } finally {
    await client.close();
  }
}

try {
  await withClient({ ORDER_UP_SERVER_API: baseUrl, ORDER_UP_ORIGIN_CONTEXT: "", ORDER_UP_ORIGIN_PROOF: "" }, async client => {
    const unbound = await client.callTool({ name: "order_up_write", arguments: {
      operation: "reply_question", arguments: [runId], text: JSON.stringify({ question_id: "q-1", attempt: 1, answer: "yes" }),
    } });
    assert.equal(unbound.isError, true);
    const unboundUpdate = await client.callTool({ name: "order_up_write", arguments: {
      operation: "update_branch", arguments: [runId, "b".repeat(40)],
    } });
    assert.equal(unboundUpdate.isError, true);
    assert.equal(requests.length, 0);
  });
  // Non-loopback or credentialed URLs must silently keep order_up tools disabled.
  for (const badUrl of ["", "https://127.0.0.1:8741", "http://example.com:8741", "http://user:pass@127.0.0.1:8741", "http://127.0.0.1:8741/sub"]) {
    await withClient({ ORDER_UP_SERVER_API: badUrl }, async (client) => {
      const list = await client.listTools();
      assert.deepEqual(list.tools.map((t) => t.name), ["buzz_read", "buzz_write"], `unexpected order_up tool for ${badUrl}`);
    });
  }

  const bound = {
    ORDER_UP_SERVER_API: baseUrl,
    ORDER_UP_API_TOKEN: apiToken,
    ORDER_UP_ORIGIN_CONTEXT: originContext,
    ORDER_UP_ORIGIN_PROOF: originProof,
  };
  for (const env of [
    { ...bound, ORDER_UP_STAGING_RELEASES: "" },
    { ...bound, ORDER_UP_STAGING_RELEASES: "1", ORDER_UP_API_TOKEN: "" },
    { ...bound, ORDER_UP_STAGING_RELEASES: "1", ORDER_UP_ORIGIN_PROOF: "" },
  ]) {
    await withClient(env, async client => {
      const { tools } = await client.listTools();
      for (const [name, operation, args] of [
        ["order_up_read", "release_status", [runId]],
        ["order_up_write", "release_staging", [runId, "b".repeat(40), "buzz-agent"]],
      ]) {
        const tool = tools.find(t => t.name === name);
        assert.ok(!tool.inputSchema.properties.operation.enum.includes(operation));
        assert.ok(!tool.description.includes(operation));
        const result = await client.callTool({ name, arguments: { operation, arguments: args } });
        assert.equal(result.isError, true);
      }
      assert.equal(requests.length, 0);
    });
  }

  await withClient({ ...bound, ORDER_UP_STAGING_RELEASES: "1" }, async (client) => {
    const list = await client.listTools();
    assert.deepEqual(list.tools.map((t) => t.name), ["buzz_read", "buzz_write", "order_up_read", "order_up_write"]);

    const call = (name, operation, args = [], text) =>
      client.callTool({ name, arguments: { operation, arguments: args, ...(text === undefined ? {} : { text }) } });

    const summary = await call("order_up_read", "summary");
    assert.ok(!summary.isError);
    assert.ok(!summary.content[0].text.includes(apiToken), "ORDER_UP_API_TOKEN leaked into tool output");
    assert.ok(summary.content[0].text.includes("[redacted]"));
    assert.equal(requests.at(-1).localHeader, "1");
    assert.equal(requests.at(-1).tokenHeader, apiToken);

    const readCluster = () => call("order_up_read", "cluster");
    assert.deepEqual(JSON.parse((await readCluster()).content[0].text), cluster);
    const history = Array(2300).fill({ lifecycle: "ended", name: "a".repeat(250) });
    const live = [{ name: "running" }, { name: "pending", lifecycle: null }];
    const capacity = { quotas: { pods_used: 2 }, worker_claims: [{ name: "worker" }] };
    cluster.snapshot = { ...capacity, warnings: [apiToken], sandboxes: [...history, ...live] };
    const compact = await readCluster();
    assert.ok(!compact.isError);
    assert.deepEqual(JSON.parse(compact.content[0].text), {
      configured: true,
      snapshot: { ...capacity, warnings: ["[redacted]"], sandboxes: live, omitted_ended_sandboxes: history.length },
    });
    cluster.snapshot.sandboxes = Array(2300).fill({ name: "x".repeat(250) });
    assert.ok((await readCluster()).isError, "never silently omit live sandboxes");
    cluster.snapshot.sandboxes = Array(20000).fill(history[0]);
    assert.ok((await readCluster()).isError, "bound the incoming snapshot too");

    const tests = await call("order_up_read", "test_health");
    assert.ok(!tests.isError);
    assert.equal(requests.at(-1).url, "/api/v1/tests");

    const digest = await call("order_up_read", "digest", ["48"]);
    assert.ok(!digest.isError);
    assert.equal(requests.at(-1).url, "/api/v1/digest?hours=48");

    const fleetDigest = await call("order_up_read", "fleet_digest", ["72"]);
    assert.ok(!fleetDigest.isError);
    assert.equal(requests.at(-1).url, "/api/v1/fleet/digest?hours=72");
    assert.ok(!fleetDigest.content[0].text.includes(apiToken), "token leaked in fleet_digest");

    const activeWork = await call("order_up_read", "active_work", ["--repo", "org/alpha"]);
    assert.ok(!activeWork.isError);
    const activeParsed = JSON.parse(activeWork.content[0].text);
    assert.equal(activeParsed.active_count, 1);
    assert.equal(activeParsed.items[0].run_id, "r1");
    assert.ok(!activeWork.content[0].text.includes(apiToken), "token leaked in active_work");

    const usage = await call("order_up_read", "company_usage", ["--window", "7d", "--repo", "org/alpha", "--dev", "alice"]);
    assert.ok(!usage.isError);
    assert.equal(requests.at(-1).url, "/api/v1/fleet/analytics?window=7d&repo=org%2Falpha&dev=alice");
    assert.equal(JSON.parse(usage.content[0].text).throughput.merged, 3);

    const fleetTests = await call("order_up_read", "fleet_test_health", ["--repo", "org/alpha", "--status", "flaky"]);
    assert.ok(!fleetTests.isError);
    const fleetTestsParsed = JSON.parse(fleetTests.content[0].text);
    assert.equal(fleetTestsParsed.count, 1);
    assert.equal(fleetTestsParsed.tests[0].test_name, "t_flake");

    const fleetLq = await call("order_up_read", "fleet_land_queue", ["--active-only", "true"]);
    assert.ok(!fleetLq.isError);
    const fleetLqParsed = JSON.parse(fleetLq.content[0].text);
    assert.equal(fleetLqParsed.count, 1);
    assert.equal(fleetLqParsed.items[0].pr_number, 10);

    // Every field the controller's attach request reads.
    const attach = { title: "Adopt task", instructions: "Finish the branch and run checks.",
      agent_id: agentId, provider: "codex", identifier: "PA-attach-1", kind: "refit", model: "buzz",
      branch: "feat/adopted", pr_url: "https://github.com/org/demo/pull/7", base: "b".repeat(40) };
    const dispatchStart = requests.length;
    const enq = await call("order_up_write", "enqueue_run", [], JSON.stringify({ target: "demo", title: "Fix it", instructions: "Do the thing", submission_id: "sub-00001234" }));
    assert.equal(requests.length, dispatchStart + 1);
    assert.ok(!enq.isError);
    assert.ok(!enq.content[0].text.includes(originProof), "ORDER_UP_ORIGIN_PROOF leaked into tool output");
    assert.equal(requests.at(-1).method, "POST");
    assert.equal(requests.at(-1).url, "/api/v1/runs");
    assert.equal(requests.at(-1).body.target_id, "demo");
    assert.equal(requests.at(-1).body.target, undefined, "the controller only reads target_id");
    assert.equal(requests.at(-1).body.submission_id, undefined, "submission_id moved to header");
    assert.equal(requests.at(-1).originContextHeader, originContext);
    assert.equal(requests.at(-1).originProofHeader, originProof);
    assert.equal(requests.at(-1).submissionIdHeader, "sub-00001234");

    const att = await call("order_up_write", "attach_session", [], JSON.stringify({ target: "demo", ...attach, submission_id: "attach-0001" }));
    assert.equal(requests.length, dispatchStart + 2);
    assert.ok(!att.isError);
    assert.equal(requests.at(-1).url, "/api/v1/runs/attach");
    assert.deepEqual(requests.at(-1).body, { target_id: "demo", ...attach });
    assert.equal(requests.at(-1).originContextHeader, originContext);
    assert.equal(requests.at(-1).originProofHeader, originProof);
    assert.equal(requests.at(-1).submissionIdHeader, "attach-0001");

    const listed = await call("order_up_read", "targets");
    assert.deepEqual(JSON.parse(listed.content[0].text).targets.slice(0, 2), [
      { id: "demo", repository: "org/demo", branch: "main" }, { id: "ou-7-abc", repository: "org/Found", branch: "master" },
    ]);
    assert.ok(!listed.content[0].text.includes("private"), "targets must not pass other snapshot data through");

    // A full repository name resolves to its target ID before the single dispatch.
    const task = { title: "Fix it", instructions: "Do the thing" };
    for (const field of ["target_id", "target"]) {
      assert.ok(!(await call("order_up_write", "enqueue_run", [], JSON.stringify({ ...task, [field]: "org/found" }))).isError);
      assert.equal(requests.at(-1).url, "/api/v1/runs");
      assert.deepEqual(requests.at(-1).body, { ...task, target_id: "ou-7-abc" });
      assert.equal(requests.at(-1).originProofHeader, originProof);
    }
    assert.ok(!(await call("order_up_write", "attach_session", [], JSON.stringify({ target_id: "org/demo", ...attach }))).isError);
    assert.equal(requests.at(-1).body.target_id, "demo");
    const dispatched = () => requests.filter((row) => row.url === "/api/v1/runs").length;
    const queued = dispatched();
    for (const [repository, reason] of [["org/absent", /no target for org\/absent/], ["org/twin", /several targets/]]) {
      const refused = await call("order_up_write", "enqueue_run", [], JSON.stringify({ ...task, target_id: repository }));
      assert.equal(refused.isError, true);
      assert.match(refused.content[0].text, reason);
    }
    snapshotStatus = 503;
    assert.match((await call("order_up_write", "enqueue_run", [], JSON.stringify({ ...task, target_id: "org/demo" }))).content[0].text, /HTTP 503.*Nothing was queued/);
    snapshotStatus = 200;
    const misnamed = await call("order_up_write", "enqueue_run", [], JSON.stringify({ repo: "org/demo", prompt: "Do the thing" }));
    assert.match(misnamed.content[0].text, /"repo" is not supported for enqueue_run\. Use only target, target_id, title, instructions/);
    const mistyped = await call("order_up_write", "enqueue_run", [], JSON.stringify({ ...task, target_id: 7 }));
    assert.match(mistyped.content[0].text, /"target_id" has the wrong type/);
    assert.equal(dispatched(), queued, "refused jobs must not be dispatched");

    const head = "b".repeat(40);
    const release = [runId, head, "buzz-sandbox-reaper", "buzz-agent"];
    const initial = requests.length;
    for (const args of [[runId, head, "production"], [...release, "extra"],
      [runId, head, "buzz-agent", "buzz-agent"], [runId, "main", "buzz-agent"]]) {
      assert.ok((await call("order_up_write", "release_staging", args)).isError);
    }
    assert.ok((await call("order_up_write", "release_staging", release, "{}")).isError);
    assert.equal(requests.length, initial);
    assert.ok(!(await call("order_up_write", "release_staging", release)).isError);
    assert.equal(requests.at(-1).method, "POST");
    assert.equal(requests.at(-1).originProofHeader, originProof);
    assert.deepEqual(requests.at(-1).body, { repository: "voltagecloud/ghost-kitchen",
      environment: "staging", sha: head, images: ["buzz-agent", "buzz-sandbox-reaper"] });
    const status = await call("order_up_read", "release_status", [runId]);
    assert.ok(!status.isError);
    const { private_log, ...publicStatus } = pendingRelease;
    assert.deepEqual(JSON.parse(status.content[0].text), publicStatus);
    assert.equal(requests.at(-1).method, "GET");
    for (releaseStatus of [null, "OK", { ...pendingRelease, run: agentId },
      { ...pendingRelease, approver: "other" }, { ...pendingRelease, step: "" },
      { ...pendingRelease, verification: "verified" }, { ...pendingRelease, recovery: {} },
      { ...pendingRelease, prs: ["https://example.org/pull/12"] }]) {
      for (const error of [await call("order_up_read", "release_status", [runId]),
        await call("order_up_write", "release_staging", release)]) {
        assert.ok(error.isError);
        assert.match(error.content[0].text, /Invalid staging status/);
      }
    }
    releaseStatus = pendingRelease;
    const result = await call("order_up_read", "run_pr", [runId]);
    assert.deepEqual(JSON.parse(result.content[0].text), { id: runId, head });
    const mismatch = await call("order_up_read", "run_pr", ["33333333-3333-4333-8333-333333333333"]);
    assert.ok(mismatch.isError);
    assert.match(mismatch.content[0].text, /unexpected Order Up run/);
    const before = requests.length;
    const unsupported = await call("order_up_write", "publish_pr", [runId, "d".repeat(40)]);
    assert.ok(unsupported.isError);
    assert.match(unsupported.content[0].text, /HTTP 400.*Unknown inbox action/);
    assert.ok(!unsupported.content[0].text.includes(apiToken));
    assert.equal(requests.length, before + 1, "a refusal must not dispatch a fallback job");
    for (const action of ["publish_pr", "merge_pr", "resume_pr", "update_branch", "close_pr"]) {
      const actionResult = await call("order_up_write", action, [runId, head]);
      assert.ok(!actionResult.isError);
      if (action === "update_branch") {
        assert.deepEqual(JSON.parse(actionResult.content[0].text), {
          ok: true,
          action: "update_branch",
          run_id: runId,
          confirmed: true,
          changed: true,
          head: updatedHead,
          previous_head: head,
          new_head: updatedHead,
          is_draft: true,
          requires_fresh_ci: true,
          requires_fresh_review: true,
          approvals_invalidated: true,
        });
      }
      const req = requests.at(-1);
      assert.equal(req.url, "/api/v1/rpc");
      assert.equal(req.method, "POST");
      assert.equal(req.tokenHeader, apiToken);
      assert.deepEqual(req.body, { action, run_id: runId, head });
      const needsOrigin = ["resume_pr", "update_branch", "close_pr"].includes(action);
      assert.equal(req.originContextHeader, needsOrigin ? originContext : undefined);
      assert.equal(req.originProofHeader, needsOrigin ? originProof : undefined);
      const count = requests.length;
      const badArgs = [[], [runId], ["124", head], [runId, "abcd"], [runId, "B".repeat(40)], [runId, head, "force"]];
      if (action === "update_branch" || action === "close_pr") {
        badArgs.push(
          ["AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA", head],
          ["00000000-0000-0000-0000-000000000000", head],
          ["org/demo", "12", head],
        );
      }
      for (const args of badArgs) {
        assert.ok((await call("order_up_write", action, args)).isError);
      }
      assert.ok((await call("order_up_write", action, [runId, head], '{"owner":"someone"}')).isError);
      assert.equal(requests.length, count);
    }
    updateBranchMock = (body) => ({
      status: 200,
      body: JSON.stringify({
        ok: true,
        action: "update_branch",
        status: "up_to_date",
        run_id: body.run_id,
        confirmed: true,
        changed: false,
        head: body.head,
        new_head: body.head,
        is_draft: false,
        requires_fresh_ci: false,
        requires_fresh_review: false,
        approvals_invalidated: false,
      }),
    });
    const upToDate = await call("order_up_write", "update_branch", [runId, head]);
    assert.ok(!upToDate.isError);
    assert.deepEqual(JSON.parse(upToDate.content[0].text), {
      ok: true,
      action: "update_branch",
      run_id: runId,
      confirmed: true,
      changed: false,
      head,
      new_head: head,
      is_draft: false,
      requires_fresh_ci: false,
      requires_fresh_review: false,
      approvals_invalidated: false,
    });
    const hostileUpdateResponses = [
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "pending", run_id: runId, confirmed: false, changed: false,
        head, previous_head: head, new_head: null, is_draft: true,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: false,
      }), pattern: /pending confirmation/ },
      { status: 202, body: JSON.stringify({
        ok: true, action: "update_branch", status: "updated", run_id: runId, confirmed: true, changed: true,
        head: updatedHead, previous_head: head, new_head: updatedHead, is_draft: false,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /unconfirmed HTTP 202/ },
      { status: 409, body: JSON.stringify({ error: "SENSITIVE_UPSTREAM_BODY", token: apiToken }), pattern: /HTTP 409/ },
      { status: 200, body: "not-json", pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "updated", run_id: agentId, confirmed: true, changed: true,
        head: updatedHead, previous_head: head, new_head: updatedHead, is_draft: false,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "up_to_date", run_id: runId, confirmed: true, changed: false,
        head, previous_head: head, new_head: head, is_draft: false,
        requires_fresh_ci: false, requires_fresh_review: false, approvals_invalidated: false,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "updated", run_id: runId, confirmed: true, changed: true,
        head, previous_head: head, new_head: head, is_draft: false,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", run_id: runId, confirmed: true, changed: true,
        head: updatedHead, previous_head: head, new_head: updatedHead, is_draft: false,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: null, run_id: runId, confirmed: true, changed: false,
        head, new_head: head, is_draft: false,
        requires_fresh_ci: false, requires_fresh_review: false, approvals_invalidated: false,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "queued", run_id: runId, confirmed: true, changed: true,
        head: updatedHead, previous_head: head, new_head: updatedHead, is_draft: false,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "up_to_date", run_id: runId, confirmed: true, changed: true,
        head: updatedHead, previous_head: head, new_head: updatedHead, is_draft: false,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "updated", run_id: runId, confirmed: true, changed: true,
        head: updatedHead, previous_head: head, new_head: updatedHead, is_draft: false,
        requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
        error: "SENSITIVE_UPSTREAM_BODY", token: apiToken,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "up_to_date", run_id: runId, confirmed: true, changed: false,
        head, new_head: head, is_draft: false,
        requires_fresh_ci: false, requires_fresh_review: false, approvals_invalidated: false,
        errors: ["SENSITIVE_UPSTREAM_BODY", apiToken],
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "updated", operation: "merge_pr", run_id: runId,
        confirmed: true, changed: true, head: updatedHead, previous_head: head, new_head: updatedHead,
        is_draft: false, requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "updated", state: "pending", run_id: runId,
        confirmed: true, changed: true, head: updatedHead, previous_head: head, new_head: updatedHead,
        is_draft: false, requires_fresh_ci: true, requires_fresh_review: true, approvals_invalidated: true,
      }), pattern: /Invalid Order Up update_branch response/ },
      { status: 200, body: JSON.stringify({
        ok: true, action: "update_branch", status: "up_to_date", run_id: runId,
        confirmed: true, changed: false, head, new_head: head,
        is_draft: false, draft: true, requires_fresh_ci: false, requires_fresh_review: false, approvals_invalidated: false,
      }), pattern: /Invalid Order Up update_branch response/ },
    ];
    for (const hostile of hostileUpdateResponses) {
      const beforeUpdate = requests.length;
      updateBranchMock = () => hostile;
      const failed = await call("order_up_write", "update_branch", [runId, head]);
      assert.equal(failed.isError, true);
      assert.match(failed.content[0].text, hostile.pattern);
      assert.ok(!failed.content[0].text.includes("SENSITIVE_UPSTREAM_BODY"));
      assert.ok(!failed.content[0].text.includes(apiToken));
      assert.equal(requests.length, beforeUpdate + 1, "update_branch must not retry");
    }
    const writeTool = list.tools.find((t) => t.name === "order_up_write");
    assert.ok(writeTool.description.includes("update_branch"));
    assert.match(writeTool.description, /owner explicitly asks to close.*first use run_pr.*close_pr.*cancel_run/);
    assert.ok(writeTool.description.includes("person-only approval"));
    assert.ok(writeTool.description.includes("exclude_paths"));

    const edit = { body_sha256: "e".repeat(64), old_text: "Wait for #5", new_text: "Merged in #6" };
    for (const [tool, operation, args, text, expected] of [
      ["order_up_read", "draft_description", [runId, head], undefined, { head }],
      ["order_up_write", "edit_draft_description", [runId, head], JSON.stringify(edit), { head, ...edit }],
      ["order_up_write", "link_replacement", [runId, agentId, "2"], undefined, { replacement_run_id: agentId, attempt: 2 }],
    ]) {
      assert.ok(!(await call(tool, operation, args, text)).isError);
      const req = requests.at(-1);
      assert.equal(req.url, "/api/v1/rpc");
      assert.equal(req.method, "POST");
      assert.equal(req.originContextHeader, originContext);
      assert.equal(req.originProofHeader, originProof);
      assert.deepEqual(req.body, { action: operation, run_id: runId, ...expected });
    }
    const callsBefore = requests.length;
    for (const args of [[runId, runId, "1"], [runId, agentId], [runId, agentId, "0"], [runId, agentId, "1.2"]]) {
      assert.ok((await call("order_up_write", "link_replacement", args)).isError);
    }
    assert.ok((await call("order_up_read", "edit_draft_description", [runId, head], JSON.stringify(edit))).isError);
    assert.ok((await call("order_up_read", "draft_description", [runId, head], "{}")).isError);
    for (const bad of [{...edit, owner}, {...edit, body_sha256: "bad"}, {...edit, old_text: ""}]) {
      assert.ok((await call("order_up_write", "edit_draft_description", [runId, head], JSON.stringify(bad))).isError);
    }
    assert.equal(requests.length, callsBefore);

    const previewKey = { attempt: 1, item_id: "width", revision: 2 };
    const postPreview = () => call("order_up_write", "share_result", [runId], JSON.stringify({
      ...previewKey, summary: "Layout", question: "Which?", artifact_ref: "buzz-v1:report:4000000000:" + key,
    }));
    assert.ok((await postPreview()).isError);
    runs[0].shares = [];
    assert.match((await postPreview()).content[0].text, /Which\?\n\[preview .* 1 width 2\]/);
    assert.equal(requests.at(-1).originProofHeader, originProof);
    assert.equal(requests.at(-1).originContextHeader, originContext);
    assert.ok(requests.at(-1).submissionIdHeader);
    assert.equal(requests.at(-1).body.author_agent_id, agentId);
    assert.equal(requests.at(-1).body.conversation_agent_id, undefined);
    const feedback = { ...previewKey, answer: "Wider" };
    assert.ok(!(await call("order_up_write", "reply_share", [runId], JSON.stringify(feedback))).isError);
    assert.deepEqual(requests.at(-1).body, { ...feedback, recipient: "tee8z", conversation_agent_id: agentId });

    delete runs[0].shares[0].artifact_ref;
    assert.ok(!(await call("order_up_write", "reply_share", [runId], JSON.stringify(feedback))).isError);
    assert.deepEqual(requests.at(-1).body, { ...feedback, recipient: "tee8z", conversation_agent_id: agentId });

    const pending = async () => JSON.parse((await call("order_up_read", "pending_questions")).content[0].text);
    const reply = () => call("order_up_write", "reply_question", [runId],
      JSON.stringify({ question_id: "q-1", attempt: 1, answer: "Use strict mode" }));
    const posts = () => requests.filter(r => r.url.endsWith("/reply") && r.body?.question_id).length;
    runs = [{ ...waiting(runId), stage: "coding", pending_question: null }];
    assert.match((await pending()).guidance, /normal chat/);
    runs = [waiting(runId), waiting(agentId)];
    const ambiguous = await pending();
    assert.match(ambiguous.guidance, /Ask which task/);
    assert.deepEqual(ambiguous.questions.map(q => q.run_id), [runId, agentId]);
    runs = [waiting(runId)];
    const unique = await pending();
    // An unrelated status request while a question is pending remains read-only.
    assert.ok(!(await call("order_up_read", "summary")).isError);
    assert.equal(requests.at(-1).url, "/api/v1/summary");
    assert.equal(posts(), 0);
    assert.deepEqual(unique.questions, [{ run_id: runId, title: "Task " + runId, question_id: "q-1", attempt: 1, prompt: "Use strict mode?" }]);
    // The card can change between reading and submitting.
    for (const change of [
      run => run.binding.conversation_agent_id = "elsewhere",
      run => run.binding.paseo_server_id = "elsewhere",
      run => run.binding.owner = "another",
      run => run.pending_question.question_id = "q-2",
      run => run.pending_question.status = "answered",
      run => run.attempt = run.pending_question.attempt = 2,
      run => run.stage = "cancelled",
    ]) {
      runs = [waiting(runId)];
      change(runs[0]);
      assert.equal((await reply()).isError, true);
    }
    runs = [waiting(runId)];
    detailStatus = 503;
    assert.equal((await reply()).isError, true);
    detailStatus = 200;
    assert.equal(posts(), 0);
    const rep = await reply();
    assert.ok(!rep.isError, rep.content[0].text);
    assert.equal(JSON.parse(rep.content[0].text).release_approval, false);
    assert.equal(posts(), 1);
    assert.equal(requests.at(-1).url, `/api/v1/runs/${runId}/reply`);
    assert.deepEqual(requests.at(-1).body, { question_id: "q-1", attempt: 1, answer: "Use strict mode" });

    runs[0].pending_question.status = "answered";
    assert.equal((await reply()).isError, true);
    assert.equal(posts(), 1);
    // A race after preflight must surface the conflict without a retry.
    runs = [waiting(runId)];
    replyStatus = 409;
    const conflict = await reply();
    assert.equal(conflict.isError, true);
    assert.match(conflict.content[0].text, /409/);
    assert.equal(posts(), 2);
    assert.ok(!(await call("order_up_write", "cancel_run", [runId])).isError);
    assert.deepEqual(requests.at(-1).body, { action: "cancel", run_id: runId });

    assert.ok(!(await call("order_up_write", "retry_run", [runId])).isError);
    assert.deepEqual(requests.at(-1).body, { action: "retry", run_id: runId });

    assert.ok(!(await call("order_up_write", "stop_sandbox", ["sb-1"])).isError);
    assert.equal(requests.at(-1).url, "/api/v1/cluster/sandboxes/sb-1/stop");

    assert.ok(!(await call("order_up_write", "spawn_worker", [], JSON.stringify({ task_id: "t1", prompt: "run tests" }))).isError);
    assert.equal(requests.at(-1).url, "/api/v1/cluster/workers/spawn");

    assert.ok(!(await call("order_up_write", "cancel_worker", ["worker-t1"])).isError);
    assert.equal(requests.at(-1).url, "/api/v1/cluster/workers/worker-t1/cancel");

    // A conversation proof routes the result. It conveys no read authority.
    const review = { target_id: "demo", kind: "review", pr_number: 42, instructions: "Review only" };
    assert.ok(!(await call("order_up_write", "enqueue_run", [], JSON.stringify(review))).isError);
    assert.deepEqual(requests.at(-1).body, review);

    const countBeforeRejections = requests.length;
    for (const extra of [{ session_id: agentId }, { pr_number: 7 }, { environment: "staging" },
      { destination: "other-chat" }, { conversation_agent_id: agentId }]) {
      const rejection = await call("order_up_write", "attach_session", [],
        JSON.stringify({ target_id: "demo", ...attach, ...extra }));
      assert.equal(rejection.isError, true);
      assert.match(rejection.content[0].text, /is not supported for attach_session/);
    }
    for (const [operation, task] of [
      ["enqueue_run", review],
      ["attach_session", { target: "demo", ...attach }],
      ["spawn_worker", { task_id: "t1", prompt: "review only" }],
    ]) {
      for (const extra of [
        { scopes: ["metrics"] }, { scopes: ["inventory"] }, { scopes: ["metrics", "inventory"] },
        { env: { SESSION_GRANT: "synthetic" } }, { grant: "replayed" }, { owner: "other" },
        { execute: true }, { approval: "pasted" }, { [Object.keys(task)[0]]: { grant: "nested" } },
      ]) {
        const rejection = await call("order_up_write", operation, [], JSON.stringify({ ...task, ...extra }));
        assert.equal(rejection.isError, true);
        assert.match(rejection.content[0].text, /authorized private session/);
      }
    }
    for (const bad of [
      ["order_up_read", "production_read", ["metrics"]],
      ["order_up_write", "execute", ["restart"]],
      ["order_up_write", "rollback", [runId]],
      ["order_up_write", "close", ["9007199254740993"]],
      ["order_up_read", "summary", ["extra"]],
      ["order_up_read", "summary", [], "{}"],
      ["order_up_read", "digest", ["999"]],
      ["order_up_read", "fleet_digest", ["999"]],
      ["order_up_read", "company_usage", ["--window", "365d"]],
      ["order_up_read", "company_usage", ["--repo", "../etc/passwd"]],
      ["order_up_read", "company_usage", ["--dev", "../alice"]],
      ["order_up_read", "active_work", ["--repo", "not-a-repo"]],
      ["order_up_read", "fleet_test_health", ["--status", "invalid"]],
      ["order_up_read", "fleet_land_queue", ["--active-only", "maybe"]],
      ["order_up_read", "enqueue_run", [], "{}"],
      ["order_up_write", "enqueue_run", [], "not-json"],
      ["order_up_write", "enqueue_run", [], "[]"],
      ["order_up_write", "enqueue_run", [], JSON.stringify({ target: "demo", title: "x", instructions: "y", conversation_agent_id: "forged" })],
      ["order_up_write", "enqueue_run", [], JSON.stringify({ target: "demo", title: "x", instructions: "y", destination: "other-chat" })],
      ["order_up_write", "enqueue_run", [], JSON.stringify({ target: "demo", title: "x", instructions: "y", owner: "other-owner" })],
      ["order_up_write", "attach_session", [], JSON.stringify({ target: "demo", ...attach, paseo_origin: {} })],
      ["order_up_write", "reply_question", ["not-a-uuid"], JSON.stringify({ question_id: "q-1", attempt: 1, answer: "ok" })],
      ["order_up_write", "reply_question", [runId], JSON.stringify({ question_id: "q-1", attempt: 0, answer: "ok" })],
      ["order_up_write", "reply_question", [runId], JSON.stringify({ question_id: "q-1", attempt: 1, answer: "ok", owner: "forged" })],
      ["order_up_write", "cancel_run", ["not-a-uuid"]],
      ["order_up_write", "stop_sandbox", ["../etc/passwd"]],
      ["order_up_write", "cancel_worker", ["Bad_Name"]],
    ]) {
      assert.equal((await call(...bad)).isError, true, `expected rejection for ${JSON.stringify(bad)}`);
    }
    assert.equal(requests.length, countBeforeRejections, "rejected calls reached order-up-server");
  });
} finally {
  mockServer.close();
}

console.log("PASS: order_up MCP tools enforce opt-in loopback URL, local headers, token redaction, and strict input validation");
