import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { updateBranchResult } from "./order-up.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const toolsPath = path.join(here, "tools.mjs");

const runId = "22222222-aaaa-4222-8222-222222222222";
const otherRunId = "33333333-bbbb-4333-8333-333333333333";
const head = "b".repeat(40);
const newHead = "e".repeat(40);
const apiToken = "order-up-secret-token-test";
const originContext = "eyJ2IjoxLCJvd25lciI6InRlZTh6Iiwic2VydmVyX2lkIjoic3J2X3Rlc3QiLCJhZ2VudF9pZCI6IjExMTExMTExLTExMTEtNDExMS04MTExLTExMTExMTExMTExMSJ9";
const originProof = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

const expectedUpdated = (overrides = {}) => ({
  ok: true,
  action: "update_branch",
  run_id: runId,
  confirmed: true,
  changed: true,
  head: newHead,
  previous_head: head,
  new_head: newHead,
  is_draft: true,
  requires_fresh_ci: true,
  requires_fresh_review: true,
  approvals_invalidated: true,
  ...overrides,
});

const validUpdated = (overrides = {}) => ({
  ...expectedUpdated(),
  status: "updated",
  ...overrides,
});

const expectedUpToDate = (overrides = {}) => ({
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
  ...overrides,
});

const validUpToDate = (overrides = {}) => ({
  ...expectedUpToDate(),
  status: "up_to_date",
  ...overrides,
});

const validPending = (overrides = {}) => ({
  ok: true,
  action: "update_branch",
  status: "pending",
  run_id: runId,
  confirmed: false,
  changed: false,
  head,
  previous_head: head,
  new_head: null,
  is_draft: true,
  requires_fresh_ci: true,
  requires_fresh_review: true,
  approvals_invalidated: false,
  ...overrides,
});

const omitKey = (obj, key) => {
  const copy = { ...obj };
  delete copy[key];
  return copy;
};

// Preload hook that stubs only the container-only @getpaseo/server MCP SDK
// imports so the real production tools.mjs runs offline with a JSON-RPC stdio
// transport over stdin/stdout.
const mcpStubPreload = `
import Module, { registerHooks } from "node:module";

const stubServerUrl = "data:text/javascript," + encodeURIComponent(\`
export class Server {
  constructor() { this._handlers = new Map(); }
  setRequestHandler(method, handler) { this._handlers.set(method, handler); }
  async connect(transport) {
    this._transport = transport;
    transport.onmessage = async (msg) => {
      if (!msg || typeof msg !== "object" || !msg.method) return;
      const handler = this._handlers.get(msg.method);
      if (!handler) {
        if (msg.id !== undefined) {
          await transport.send({ jsonrpc: "2.0", id: msg.id, error: { code: -32601, message: "method not found" } });
        }
        return;
      }
      try {
        const result = await handler({ method: msg.method, params: msg.params ?? {} }, {});
        if (msg.id !== undefined) await transport.send({ jsonrpc: "2.0", id: msg.id, result });
      } catch (err) {
        if (msg.id !== undefined) {
          await transport.send({ jsonrpc: "2.0", id: msg.id, error: { code: -32000, message: String(err?.message ?? err) } });
        }
      }
    };
    await transport.start();
  }
}
\`);

const stubStdioUrl = "data:text/javascript," + encodeURIComponent(\`
export class ReadBuffer {
  constructor() { this._buf = ""; }
  append(chunk) { this._buf += chunk.toString("utf8"); }
  readMessage() {
    const idx = this._buf.indexOf("\\\\n");
    if (idx === -1) return null;
    const line = this._buf.slice(0, idx).replace(/\\\\r$/, "");
    this._buf = this._buf.slice(idx + 1);
    return line ? JSON.parse(line) : null;
  }
  clear() { this._buf = ""; }
}
export function serializeMessage(msg) { return JSON.stringify(msg) + "\\\\n"; }
\`);

const origResolveFilename = Module._resolveFilename;
Module._resolveFilename = function (request, parent, isMain, options) {
  if (request === "@modelcontextprotocol/server") return "/__stub__/mcp-server.mjs";
  return origResolveFilename.call(this, request, parent, isMain, options);
};

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.endsWith("/__stub__/mcp-server.mjs")) {
      return { url: stubServerUrl, shortCircuit: true };
    }
    if (specifier.includes("@modelcontextprotocol/sdk/dist/esm/shared/stdio.js")) {
      return { url: stubStdioUrl, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});
`;

async function withToolsProcess(extraEnv, fn) {
  const child = spawn(
    process.execPath,
    ["--import", `data:text/javascript,${encodeURIComponent(mcpStubPreload)}`, toolsPath],
    {
      env: {
        ...process.env,
        BUZZ_PRIVATE_KEY: "a".repeat(64),
        BUZZ_PASEO_OWNER: "c".repeat(64),
        ...extraEnv,
      },
      stdio: ["pipe", "pipe", "pipe"],
    },
  );
  let stderr = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => { stderr += chunk; });

  let buf = "";
  let nextId = 1;
  const pending = new Map();
  child.stdout.setEncoding("utf8");
  child.stdout.on("data", (chunk) => {
    buf += chunk;
    for (;;) {
      const idx = buf.indexOf("\n");
      if (idx === -1) break;
      const line = buf.slice(0, idx).replace(/\r$/, "");
      buf = buf.slice(idx + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      const entry = pending.get(msg.id);
      if (entry) {
        pending.delete(msg.id);
        if (msg.error) entry.reject(new Error(msg.error.message));
        else entry.resolve(msg.result);
      }
    }
  });
  child.once("exit", (code, signal) => {
    for (const entry of pending.values()) {
      entry.reject(new Error(`tools.mjs exited early (${code ?? signal}): ${stderr}`));
    }
    pending.clear();
  });

  const rpc = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
  });

  const callTool = (name, operation, args = [], text) =>
    rpc("tools/call", {
      name,
      arguments: { operation, arguments: args, ...(text === undefined ? {} : { text }) },
    });

  try {
    await fn({ rpc, callTool });
  } finally {
    child.stdin.end();
    await new Promise((resolve) => {
      if (child.exitCode !== null || child.signalCode !== null) return resolve();
      child.once("exit", resolve);
      child.kill("SIGTERM");
    });
  }
}

test("updateBranchResult validates updated and up_to_date responses and strips extra fields", () => {
  for (const is_draft of [true, false]) {
    const updated = JSON.parse(updateBranchResult(
      JSON.stringify({
        ...validUpdated({ is_draft }),
        operation: "update_branch",
        state: "updated",
        draft: is_draft,
        error: null,
        errors: null,
        extra_secret: "strip-me",
      }),
      runId,
      head,
      200,
    ));
    assert.deepEqual(updated, expectedUpdated({ is_draft }));

    const upToDate = JSON.parse(updateBranchResult(
      JSON.stringify({
        ...validUpToDate({ is_draft }),
        operation: "update_branch",
        state: "up_to_date",
        draft: is_draft,
        error: null,
        errors: null,
        extra_secret: "strip-me",
      }),
      runId,
      head,
      200,
    ));
    assert.deepEqual(upToDate, expectedUpToDate({ is_draft }));
  }
});

test("updateBranchResult fails closed on HTTP 200 pending, bare HTTP 202, and HTTP errors without body leakage", () => {
  assert.throws(
    () => updateBranchResult(JSON.stringify(validPending()), runId, head, 200),
    /pending confirmation/,
  );
  assert.throws(
    () => updateBranchResult(JSON.stringify(validPending({ status: "pending" })), runId, head, 200),
    /pending confirmation/,
  );
  for (const statusCode of [201, 202, 204]) {
    assert.throws(
      () => updateBranchResult(JSON.stringify(validUpdated()), runId, head, statusCode),
      new RegExp(`unconfirmed HTTP ${statusCode}`),
    );
  }
  for (const statusCode of [400, 403, 404, 409, 422, 500, 502]) {
    assert.throws(
      () => updateBranchResult(`{"error":"RAW_SECRET_LEAK_${statusCode}"}`, runId, head, statusCode),
      (err) => {
        assert.match(err.message, new RegExp(`HTTP ${statusCode}`));
        assert.ok(!err.message.includes("RAW_SECRET_LEAK"));
        return true;
      },
    );
  }
});

test("updateBranchResult rejects malformed, mismatched, and contradictory bodies", () => {
  const badBodies = [
    "",
    "not json",
    "null",
    "[]",
    '"ok"',
    "42",
    JSON.stringify(validUpdated({ ok: false })),
    JSON.stringify(validUpdated({ ok: "true" })),
    JSON.stringify(validUpdated({ action: "publish_pr" })),
    JSON.stringify(validUpdated({ run_id: otherRunId })),
    JSON.stringify(validUpdated({ run_id: runId.toUpperCase() })),
    JSON.stringify(validUpdated({ is_draft: "true" })),
    JSON.stringify(validUpdated({ is_draft: null })),
    JSON.stringify(validUpdated({ confirmed: false, changed: true })),
    // Updated contradictions
    JSON.stringify(validUpdated({ head, new_head: head })),
    JSON.stringify(validUpdated({ head: newHead.toUpperCase(), new_head: newHead.toUpperCase() })),
    JSON.stringify(validUpdated({ head: "e".repeat(39), new_head: "e".repeat(39) })),
    JSON.stringify(validUpdated({ new_head: "f".repeat(40) })),
    JSON.stringify(validUpdated({ new_head: null })),
    JSON.stringify(validUpdated({ previous_head: otherRunId })),
    JSON.stringify(validUpdated({ previous_head: newHead })),
    JSON.stringify((() => { const v = validUpdated(); delete v.previous_head; return v; })()),
    JSON.stringify(validUpdated({ requires_fresh_ci: false })),
    JSON.stringify(validUpdated({ requires_fresh_review: false })),
    JSON.stringify(validUpdated({ approvals_invalidated: false })),
    JSON.stringify(omitKey(validUpdated(), "status")),
    JSON.stringify(validUpdated({ status: null })),
    JSON.stringify(validUpdated({ status: "" })),
    JSON.stringify(validUpdated({ status: "unknown" })),
    JSON.stringify(validUpdated({ status: "UPDATED" })),
    JSON.stringify(validUpdated({ status: "up_to_date" })),
    JSON.stringify(validUpdated({ status: "pending" })),
    JSON.stringify(validUpdated({ error: "LEAK_ERROR_UNIT" })),
    JSON.stringify(validUpdated({ error: "" })),
    JSON.stringify(validUpdated({ error: false })),
    JSON.stringify(validUpdated({ error: 0 })),
    JSON.stringify(validUpdated({ error: { message: "LEAK_ERROR_OBJ" } })),
    JSON.stringify(validUpdated({ errors: ["LEAK_ERRORS_UNIT"] })),
    JSON.stringify(validUpdated({ errors: [] })),
    JSON.stringify(validUpdated({ errors: "LEAK_ERRORS_STR" })),
    JSON.stringify(validUpdated({ operation: "publish_pr" })),
    JSON.stringify(validUpdated({ operation: null })),
    JSON.stringify(validUpdated({ state: "up_to_date" })),
    JSON.stringify(validUpdated({ state: "pending" })),
    JSON.stringify(validUpdated({ state: "failed" })),
    JSON.stringify(validUpdated({ state: null })),
    JSON.stringify(validUpdated({ is_draft: true, draft: false })),
    JSON.stringify(validUpdated({ is_draft: false, draft: true })),
    JSON.stringify(validUpdated({ draft: null })),
    JSON.stringify(validUpdated({ draft: "true" })),
    // up_to_date contradictions
    JSON.stringify(validUpToDate({ previous_head: head })),
    JSON.stringify(validUpToDate({ previous_head: null })),
    JSON.stringify(validUpToDate({ head: newHead, new_head: newHead })),
    JSON.stringify(validUpToDate({ new_head: newHead })),
    JSON.stringify(validUpToDate({ new_head: null })),
    JSON.stringify(validUpToDate({ requires_fresh_ci: true })),
    JSON.stringify(validUpToDate({ requires_fresh_review: true })),
    JSON.stringify(validUpToDate({ approvals_invalidated: true })),
    JSON.stringify(omitKey(validUpToDate(), "status")),
    JSON.stringify(validUpToDate({ status: null })),
    JSON.stringify(validUpToDate({ status: "unknown" })),
    JSON.stringify(validUpToDate({ status: "updated" })),
    JSON.stringify(validUpToDate({ status: "pending" })),
    JSON.stringify(validUpToDate({ error: "LEAK_ERROR_UP_TO_DATE" })),
    JSON.stringify(validUpToDate({ errors: ["LEAK_ERRORS_UP_TO_DATE"] })),
    JSON.stringify(validUpToDate({ errors: [] })),
    JSON.stringify(validUpToDate({ operation: "merge_pr" })),
    JSON.stringify(validUpToDate({ state: "updated" })),
    JSON.stringify(validUpToDate({ state: null })),
    JSON.stringify(validUpToDate({ is_draft: false, draft: true })),
    JSON.stringify(validUpToDate({ is_draft: true, draft: false })),
    // pending contradictions (must fail as invalid, not pending)
    JSON.stringify(validPending({ new_head: head })),
    JSON.stringify((() => { const v = validPending(); delete v.new_head; return v; })()),
    JSON.stringify((() => { const v = validPending(); delete v.previous_head; return v; })()),
    JSON.stringify(validPending({ head: newHead })),
    JSON.stringify(validPending({ previous_head: newHead })),
    JSON.stringify(validPending({ requires_fresh_ci: false })),
    JSON.stringify(validPending({ requires_fresh_review: false })),
    JSON.stringify(validPending({ approvals_invalidated: true })),
    JSON.stringify(omitKey(validPending(), "status")),
    JSON.stringify(validPending({ status: null })),
    JSON.stringify(validPending({ status: "queued" })),
    JSON.stringify(validPending({ status: "updated" })),
    JSON.stringify(validPending({ status: "up_to_date" })),
    JSON.stringify(validPending({ error: "LEAK_ERROR_PENDING" })),
    JSON.stringify(validPending({ errors: ["LEAK_ERRORS_PENDING"] })),
    JSON.stringify(validPending({ operation: "resume_pr" })),
    JSON.stringify(validPending({ state: "updated" })),
    JSON.stringify(validPending({ is_draft: true, draft: false })),
  ];
  for (const body of badBodies) {
    assert.throws(
      () => updateBranchResult(body, runId, head, 200),
      (err) => {
        assert.match(err.message, /Invalid Order Up update_branch response/);
        assert.ok(!err.message.includes("LEAK_"));
        return true;
      },
      `expected rejection for ${body}`,
    );
  }
});

test("tools.mjs end-to-end validates update_branch and close_pr over stubbed transport without retries or leaking errors, preserving other actions", async () => {
  const requests = [];
  const redirectedRequests = [];
  const redirectSentinelPath = "/api/v1/close-pr-redirect-sentinel";
  let runStage = "pr_open";
  let nextReply = { status: 200, body: JSON.stringify(validUpdated()) };

  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8");
      const body = raw ? JSON.parse(raw) : null;
      requests.push({
        method: req.method,
        url: req.url,
        headers: req.headers,
        body,
      });
      if (req.url === redirectSentinelPath) {
        redirectedRequests.push({ method: req.method, url: req.url, headers: req.headers, body });
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ ok: true, sentinel: true }));
        return;
      }
      if (req.method === "GET" && req.url === `/api/v1/runs/${runId}/pr-status`) {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ id: runId, head, stage: runStage }));
        return;
      }
      if (req.method === "GET" && req.url === `/api/v1/runs/${runId}`) {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ run: { id: runId, head, stage: runStage } }));
        return;
      }
      if (req.method === "POST" && req.url === "/api/v1/rpc") {
        if (body?.action === "update_branch" || body?.action === "close_pr") {
          if (nextReply.disconnect) return res.destroy();
          if (nextReply.partialBody !== undefined) {
            const { socket } = req;
            const partial = nextReply.partialBody;
            const headers = { "Content-Type": "application/json" };
            if (nextReply.chunked) {
              headers["Transfer-Encoding"] = "chunked";
            } else {
              headers["Content-Length"] = String(Buffer.byteLength(partial) + 64);
            }
            res.writeHead(nextReply.status ?? 200, headers);
            res.write(partial, () => socket.end());
            return;
          }
          res.writeHead(nextReply.status, {
            "Content-Type": "application/json",
            ...(nextReply.headers ?? {}),
          });
          res.end(nextReply.body);
          return;
        }
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ ok: true, action: body?.action }));
        return;
      }
      res.writeHead(404, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ error: "not found" }));
    });
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}`;

  try {
    // Unbound conversation must still fail closed before any HTTP request.
    await withToolsProcess(
      { ORDER_UP_SERVER_API: baseUrl, ORDER_UP_API_TOKEN: apiToken, ORDER_UP_ORIGIN_CONTEXT: "", ORDER_UP_ORIGIN_PROOF: "" },
      async ({ callTool }) => {
        const res = await callTool("order_up_write", "update_branch", [runId, head]);
        assert.equal(res.isError, true);
        assert.equal((await callTool("order_up_write", "close_pr", [runId, head])).isError, true);
        assert.equal(requests.length, 0);
      },
    );

    await withToolsProcess(
      {
        ORDER_UP_SERVER_API: baseUrl,
        ORDER_UP_API_TOKEN: apiToken,
        ORDER_UP_ORIGIN_CONTEXT: originContext,
        ORDER_UP_ORIGIN_PROOF: originProof,
      },
      async ({ callTool }) => {
        // 1. Valid updated response
        nextReply = {
          status: 200,
          body: JSON.stringify({ ...validUpdated({ is_draft: true }), untrusted_extra: "drop-me" }),
        };
        const updatedRes = await callTool("order_up_write", "update_branch", [runId, head]);
        assert.equal(updatedRes.isError, undefined);
        assert.deepEqual(JSON.parse(updatedRes.content[0].text), expectedUpdated({ is_draft: true }));
        assert.equal(requests.length, 1);
        assert.equal(requests[0].headers["x-order-up-origin-context"], originContext);
        assert.equal(requests[0].headers["x-order-up-origin-proof"], originProof);
        assert.equal(requests[0].headers["x-order-up-token"], apiToken);
        assert.deepEqual(requests[0].body, { action: "update_branch", run_id: runId, head });

        // 2. Valid up_to_date response
        nextReply = { status: 200, body: JSON.stringify(validUpToDate({ is_draft: false })) };
        const upToDateRes = await callTool("order_up_write", "update_branch", [runId, head]);
        assert.equal(upToDateRes.isError, undefined);
        assert.deepEqual(JSON.parse(upToDateRes.content[0].text), expectedUpToDate({ is_draft: false }));
        assert.equal(requests.length, 2);

        // 3. HTTP 200 pending fails closed with no retry
        nextReply = { status: 200, body: JSON.stringify(validPending()) };
        const pendingRes = await callTool("order_up_write", "update_branch", [runId, head]);
        assert.equal(pendingRes.isError, true);
        assert.match(pendingRes.content[0].text, /pending confirmation/);
        assert.equal(requests.length, 3);

        // 4. Bare HTTP 202 fails closed with no retry and no raw body leakage
        nextReply = { status: 202, body: '{"message":"ACCEPTED_RAW_SECRET"}' };
        const acceptedRes = await callTool("order_up_write", "update_branch", [runId, head]);
        assert.equal(acceptedRes.isError, true);
        assert.match(acceptedRes.content[0].text, /unconfirmed HTTP 202/);
        assert.ok(!acceptedRes.content[0].text.includes("ACCEPTED_RAW_SECRET"));
        assert.equal(requests.length, 4);

        // 5. HTTP 403/500 refusals fail closed with no retry and no raw error body leakage
        for (const code of [403, 409, 500]) {
          const before = requests.length;
          nextReply = { status: code, body: JSON.stringify({ error: `SECRET_REFUSAL_${code}`, token: apiToken }) };
          const errRes = await callTool("order_up_write", "update_branch", [runId, head]);
          assert.equal(errRes.isError, true);
          assert.match(errRes.content[0].text, new RegExp(`HTTP ${code}`));
          assert.ok(!errRes.content[0].text.includes(`SECRET_REFUSAL_${code}`));
          assert.ok(!errRes.content[0].text.includes(apiToken));
          assert.equal(requests.length, before + 1);
        }

        // 6. Malformed and contradictory HTTP 200 responses fail closed with no retry and no raw body leakage
        for (const badBody of [
          "<html>bad gateway RAW_BODY_LEAK_HTML</html>",
          JSON.stringify(validUpdated({ run_id: otherRunId })),
          JSON.stringify(validUpdated({ head, new_head: head })),
          JSON.stringify(validUpToDate({ previous_head: head })),
          JSON.stringify(validPending({ approvals_invalidated: true })),
          JSON.stringify({ ...omitKey(validUpdated(), "status"), secret: "RAW_BODY_LEAK_MISSING_STATUS" }),
          JSON.stringify({ ...omitKey(validUpToDate(), "status"), secret: "RAW_BODY_LEAK_MISSING_STATUS_UPTODATE" }),
          JSON.stringify({ ...omitKey(validPending(), "status"), secret: "RAW_BODY_LEAK_MISSING_STATUS_PENDING" }),
          JSON.stringify(validUpdated({ status: null, secret: "RAW_BODY_LEAK_NULL_STATUS" })),
          JSON.stringify(validUpdated({ status: "unknown", secret: "RAW_BODY_LEAK_UNKNOWN_STATUS" })),
          JSON.stringify(validUpdated({ status: "up_to_date", secret: "RAW_BODY_LEAK_MISMATCH_STATUS" })),
          JSON.stringify(validUpToDate({ status: "updated", secret: "RAW_BODY_LEAK_MISMATCH_UPTODATE" })),
          JSON.stringify(validPending({ status: "updated", secret: "RAW_BODY_LEAK_MISMATCH_PENDING" })),
          JSON.stringify(validUpdated({ error: "RAW_BODY_LEAK_ERROR_FIELD", token: apiToken })),
          JSON.stringify(validUpToDate({ errors: ["RAW_BODY_LEAK_ERRORS_FIELD", apiToken] })),
          JSON.stringify(validUpdated({ errors: [], secret: "RAW_BODY_LEAK_EMPTY_ERRORS" })),
          JSON.stringify(validPending({ error: "RAW_BODY_LEAK_PENDING_ERROR" })),
          JSON.stringify(validUpdated({ operation: "publish_pr", secret: "RAW_BODY_LEAK_OP_ALIAS" })),
          JSON.stringify(validUpdated({ state: "pending", secret: "RAW_BODY_LEAK_STATE_ALIAS" })),
          JSON.stringify(validUpToDate({ state: "updated", secret: "RAW_BODY_LEAK_STATE_UPTODATE" })),
          JSON.stringify(validUpdated({ is_draft: true, draft: false, secret: "RAW_BODY_LEAK_DRAFT_ALIAS" })),
          JSON.stringify(validUpToDate({ is_draft: false, draft: true, secret: "RAW_BODY_LEAK_DRAFT_UPTODATE" })),
        ]) {
          const before = requests.length;
          nextReply = { status: 200, body: badBody };
          const badRes = await callTool("order_up_write", "update_branch", [runId, head]);
          assert.equal(badRes.isError, true, `expected error for ${badBody}`);
          assert.match(badRes.content[0].text, /Invalid Order Up update_branch response/);
          assert.ok(!badRes.content[0].text.includes("bad gateway"));
          assert.ok(!badRes.content[0].text.includes("RAW_BODY_LEAK"));
          assert.ok(!badRes.content[0].text.includes(apiToken));
          assert.equal(requests.length, before + 1);
        }

        const close = (args, text) => callTool("order_up_write", "close_pr", args, text);
        const beforeClose = requests.length;
        for (const args of [[], [runId], [runId, head, "force"], ["42", head],
          [runId.toUpperCase(), head], ["00000000-0000-0000-0000-000000000000", head],
          [runId, head.toUpperCase()], [runId, head.slice(1)], [runId, head + "a"]]) {
          assert.equal((await close(args)).isError, true);
        }
        assert.equal((await close([runId, head], "")).isError, true);
        assert.equal((await close([runId, head], '{"pr":42}')).isError, true);
        assert.equal((await callTool("order_up_read", "close_pr", [runId, head])).isError, true);
        assert.equal(requests.length, beforeClose);

        // tee8z/order-up #389 includes PR metadata. Keep the tool output allowlisted.
        const pr = { pr_url: "https://github.com/org/demo/pull/42", branch: "order-up/demo" };
        const closed = { ok: true, action: "close_pr", run_id: runId, head,
          confirmed: true, status: "closed", changed: true, merged: false };
        for (const outcome of [closed, { ...closed, status: "already_closed", changed: false }]) {
          nextReply = { status: 200, body: JSON.stringify({ ...pr, ...outcome }) };
          const result = await close([runId, head]);
          assert.equal(result.isError, undefined);
          assert.deepEqual(JSON.parse(result.content[0].text), outcome);
          const req = requests.at(-1);
          assert.equal(req.method, "POST");
          assert.equal(req.url, "/api/v1/rpc");
          assert.deepEqual(req.body, { action: "close_pr", run_id: runId, head });
          assert.equal(req.headers["x-order-up-origin-context"], originContext);
          assert.equal(req.headers["x-order-up-origin-proof"], originProof);
          assert.equal(req.headers["x-order-up-token"], apiToken);
        }
        assert.equal(requests.length, beforeClose + 2);
        for (const reply of [
          { disconnect: true }, { status: 200, body: "RAW_BODY_LEAK" },
          { status: 200, body: '{"ok":true}' },
          ...[202, 400, 403, 409, 500].map(status => ({ status, body: JSON.stringify({ ...pr, ...closed }) })),
          ...[{ ok: false }, { run_id: otherRunId }, { head: newHead }, { action: "merge_pr" },
            { status: "pending" }, { changed: false }, { status: "already_closed" },
            { changed: undefined }, { changed: "true" }, { confirmed: false },
            { confirmed: undefined }, { confirmed: "true" }, { merged: true },
            { merged: undefined }, { closed: false }, { state: "open" }, { operation: "cancel" },
            { error: "RAW_BODY_LEAK" }, { errors: [apiToken] }]
            .map(fields => ({ status: 200, body: JSON.stringify({ ...pr, ...closed, ...fields }) })),
        ]) {
          nextReply = reply;
          const before = requests.length;
          const failed = await close([runId, head]);
          assert.equal(failed.isError, true);
          assert.match(failed.content[0].text, /unconfirmed.*run_pr/);
          assert.doesNotMatch(failed.content[0].text, /RAW_BODY_LEAK|order-up-secret-token-test/);
          assert.equal(requests.length, before + 1);
        }

        // HTTP 200 headers followed by a partial body and premature EOF must
        // fail closed through boundedText's catch without retrying or leaking.
        const partialLeak = `{"ok":true,"action":"close_pr","secret":"RAW_BODY_LEAK_PARTIAL","token":"${apiToken}"`;
        for (const reply of [
          { status: 200, partialBody: partialLeak, chunked: false },
          { status: 200, partialBody: partialLeak, chunked: true },
        ]) {
          nextReply = reply;
          const before = requests.length;
          const failed = await close([runId, head]);
          assert.equal(failed.isError, true);
          assert.match(failed.content[0].text, /unconfirmed.*run_pr.*Do not repeat the write/);
          assert.doesNotMatch(
            failed.content[0].text,
            /RAW_BODY_LEAK|order-up-secret-token-test|terminated|UND_ERR_SOCKET/,
          );
          assert.deepEqual(
            requests.slice(before).map(req => [req.method, req.url, req.body]),
            [["POST", "/api/v1/rpc", { action: "close_pr", run_id: runId, head }]],
          );
          assert.equal(redirectedRequests.length, 0);
        }

        // HTTP 307/308 redirects must fail closed without replaying POST to Location.
        for (const status of [307, 308]) {
          nextReply = {
            status,
            headers: { Location: redirectSentinelPath },
            body: JSON.stringify({ error: `RAW_BODY_LEAK_REDIRECT_${status}`, token: apiToken }),
          };
          const before = requests.length;
          const failed = await close([runId, head]);
          assert.equal(failed.isError, true);
          assert.match(failed.content[0].text, /unconfirmed.*run_pr.*Do not repeat the write/);
          assert.doesNotMatch(
            failed.content[0].text,
            /RAW_BODY_LEAK|order-up-secret-token-test|close-pr-redirect-sentinel|redirect/i,
          );
          assert.deepEqual(
            requests.slice(before).map(req => [req.method, req.url, req.body]),
            [["POST", "/api/v1/rpc", { action: "close_pr", run_id: runId, head }]],
          );
          assert.equal(redirectedRequests.length, 0);
        }

        // A lost response can leave reconciliation pending. A read of the same
        // head is not proof of closure, even after earlier successful calls.
        const beforeFailure = requests.length;
        nextReply = { disconnect: true };
        const uncertain = await close([runId, head]);
        assert.equal(uncertain.isError, true);
        assert.match(uncertain.content[0].text, /unconfirmed.*Do not repeat the write/);
        runStage = "pending";
        const pending = await callTool("order_up_read", "run_pr", [runId]);
        assert.equal(pending.isError, undefined);
        assert.deepEqual(JSON.parse(pending.content[0].text), { id: runId, head, stage: "pending" });
        assert.deepEqual(requests.slice(beforeFailure).map(req => [req.method, req.url, req.body]), [
          ["POST", "/api/v1/rpc", { action: "close_pr", run_id: runId, head }],
          ["GET", `/api/v1/runs/${runId}/pr-status`, null],
        ]);
        runStage = "pr_open";

        // 7. Other OrderUp read/write actions remain compatible
        const runPrRes = await callTool("order_up_read", "run_pr", [runId]);
        assert.equal(runPrRes.isError, undefined);
        assert.equal(JSON.parse(runPrRes.content[0].text).head, head);

        for (const action of ["publish_pr", "merge_pr", "resume_pr", "verify_pr"]) {
          const otherRes = await callTool("order_up_write", action, [runId, head]);
          assert.equal(otherRes.isError, undefined);
          assert.deepEqual(JSON.parse(otherRes.content[0].text), { ok: true, action });
        }
        const cancelRes = await callTool("order_up_write", "cancel_run", [runId]);
        assert.equal(cancelRes.isError, undefined);
        assert.deepEqual(JSON.parse(cancelRes.content[0].text), { ok: true, action: "cancel" });
      },
    );
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
});
