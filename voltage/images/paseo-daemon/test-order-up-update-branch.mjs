import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";
import { parseConversationOrigin, updateBranchRequest, updateBranchResponse } from "./order-up.mjs";

const runId = "22222222-2222-4222-8222-222222222222";
const head = "b".repeat(40);
const freshHead = "e".repeat(40);
const originContext = Buffer.from(JSON.stringify({
  v: 1,
  owner: "tee8z",
  server_id: "srv_test",
  agent_id: "11111111-1111-4111-8111-111111111111",
})).toString("base64url");
const originProof = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

test("parseConversationOrigin accepts valid v1 origin and rejects missing or malformed proof locally", () => {
  const origin = parseConversationOrigin(originContext, originProof);
  assert.deepEqual(origin, {
    v: 1,
    owner: "tee8z",
    server_id: "srv_test",
    agent_id: "11111111-1111-4111-8111-111111111111",
  });

  const missingOwner = Buffer.from(JSON.stringify({ v: 1, owner: " ", server_id: "srv_test", agent_id: "a" })).toString("base64url");
  const wrongVersion = Buffer.from(JSON.stringify({ v: 2, owner: "tee8z", server_id: "srv_test", agent_id: "a" })).toString("base64url");
  for (const [ctx, proof] of [
    ["", originProof],
    [originContext, ""],
    [originContext, undefined],
    [undefined, originProof],
    [originContext, "0".repeat(63)],
    [originContext, "A".repeat(64)],
    [originContext, "not-hex"],
    ["not-valid-json", originProof],
    [missingOwner, originProof],
    [wrongVersion, originProof],
  ]) {
    assert.throws(
      () => parseConversationOrigin(ctx, proof),
      /Order Up conversation binding unavailable/,
    );
  }
});

test("updateBranchRequest enforces [original run UUID, full lowercase 40-hex SHA] without text or extra args", () => {
  assert.deepEqual(updateBranchRequest([runId, head], undefined), {
    action: "update_branch",
    run_id: runId,
    head,
  });

  for (const [args, text] of [
    [[], undefined],
    [[runId], undefined],
    [["not-a-uuid", head], undefined],
    [["123", head], undefined],
    [[runId, "abcd"], undefined],
    [[runId, "b".repeat(39)], undefined],
    [[runId, "b".repeat(41)], undefined],
    [[runId, "B".repeat(40)], undefined],
    [[runId, "main"], undefined],
    [[runId, "master"], undefined],
    [[runId, "refs/heads/main"], undefined],
    [[runId, "https://github.com/org/repo/pull/7"], undefined],
    [[runId, head, "org/repo"], undefined],
    [[runId, head, "main"], undefined],
    [[runId, head, "https://github.com/org/repo"], undefined],
    [[runId, head, "force"], undefined],
    [[runId, head], ""],
    [[runId, head], "{}"],
    [[runId, head], '{"branch":"main"}'],
    [[runId, head], '{"owner":"forged"}'],
    [null, undefined],
  ]) {
    assert.throws(
      () => updateBranchRequest(args, text),
      /update_branch requires \[original run UUID, full lowercase commit SHA\] without text/,
    );
  }
});

const otherRunId = "33333333-3333-4333-8333-333333333333";

test("updateBranchResponse handles positive, pending, no-op, denied, contradictory, and ambiguous payloads fail-closed", () => {
  // Positive: confirmed HTTP 200 with a different full lowercase head; arbitrary upstream fields stripped.
  const updated = JSON.parse(updateBranchResponse(JSON.stringify({
    ok: true, action: "update_branch", run_id: runId, status: "updated", head: freshHead, draft: true,
    secret_token: "synthetic-upstream-secret", extra_field: "must-not-surface",
  }), 200, head, runId));
  assert.deepEqual(updated, {
    ok: true,
    action: "update_branch",
    run_id: runId,
    status: "updated",
    head: freshHead,
    draft: true,
  });

  // Accepted for processing (HTTP 202 and accepted/pending 200) normalizes to pending with run_pr guidance.
  for (const [status, body] of [
    [202, { ok: true, action: "update_branch", extra: "hidden" }],
    [202, { ok: true, action: "update_branch", status: "accepted", head }],
    [202, { ok: true, action: "update_branch", status: "pending" }],
    [202, { ok: true, action: "update_branch", state: "accepted", run_id: runId }],
    [200, { ok: true, action: "update_branch", status: "pending" }],
    [200, { ok: true, action: "update_branch", status: "accepted", head }],
  ]) {
    const res = JSON.parse(updateBranchResponse(JSON.stringify(body), status, head, runId));
    assert.equal(res.status, "pending");
    assert.equal(res.head, undefined);
    assert.equal(res.extra, undefined);
    assert.match(res.message, /run_pr/);
  }

  // No-op: already up to date with original head.
  const noop = JSON.parse(updateBranchResponse(JSON.stringify({
    ok: true, action: "update_branch", status: "up_to_date", head, internal: "strip-me",
  }), 200, head, runId));
  assert.deepEqual(noop, {
    ok: true,
    action: "update_branch",
    status: "up_to_date",
    head,
  });

  // Denied / explicit failures in 2xx JSON fail closed with sanitized error messages.
  for (const body of [
    { ok: false, error: "PR has merge conflicts secret=synthetic-leak-1" },
    { error: "Unknown inbox action: update_branch secret=synthetic-leak-2" },
    { error: { message: "Forbidden", secret: "synthetic-leak-3" } },
    { ok: true, errors: ["synthetic-leak-4"] },
  ]) {
    assert.throws(
      () => updateBranchResponse(JSON.stringify(body), 200, head, runId),
      (err) => {
        assert.match(err.message, /Order Up update_branch refused\. Recheck run_pr before retrying\./);
        assert.ok(!err.message.includes("synthetic-leak"));
        return true;
      },
    );
  }

  // 202 with explicit completion or conflicting head, empty/unknown 2xx JSON,
  // mismatched head/status/operation/identity, and malformed payloads fail closed.
  for (const [raw, status] of [
    // 202 contradictory completion or changed head
    [JSON.stringify({ ok: true, action: "update_branch", status: "updated", head: freshHead }), 202],
    [JSON.stringify({ ok: true, action: "update_branch", state: "updated", head: freshHead }), 202],
    [JSON.stringify({ ok: true, action: "update_branch", status: "up_to_date", head }), 202],
    [JSON.stringify({ ok: true, action: "update_branch", head: freshHead }), 202],
    [JSON.stringify({ ok: true, action: "update_branch", status: "pending", head: freshHead }), 202],
    // Empty / unknown / unsupported 2xx JSON
    ["{}", 200],
    ["{}", 202],
    [JSON.stringify({ foo: "bar" }), 200],
    [JSON.stringify({ foo: "bar" }), 202],
    [JSON.stringify({ ok: true }), 200],
    [JSON.stringify({ ok: true, action: "update_branch" }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", head: freshHead }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "completed", head: freshHead }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "queued" }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "updated", head: freshHead }), 201],
    // Mismatched head / status / state
    [JSON.stringify({ ok: true, action: "update_branch", status: "updated", head }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "updated" }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "up_to_date", head: freshHead }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "up_to_date" }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "pending", head: freshHead }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "pending", state: "updated" }), 200],
    // Mismatched operation / identity
    [JSON.stringify({ ok: true, action: "merge_pr", status: "updated", head: freshHead }), 200],
    [JSON.stringify({ ok: true, operation: "publish_pr", status: "updated", head: freshHead }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", run_id: otherRunId, status: "updated", head: freshHead }), 200],
    // Malformed / non-object / bad head or draft
    ["", 200],
    ["", 204],
    ["<html>502</html>", 200],
    ["null", 200],
    ["[]", 200],
    ['"ok"', 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "updated", head: "not-a-sha" }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "updated", head: "E".repeat(40) }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "updated", head: freshHead, draft: "yes" }), 200],
  ]) {
    assert.throws(
      () => updateBranchResponse(raw, status, head, runId),
      /Invalid update_branch response/,
    );
  }

  // Missing or invalid expectedHead fails closed.
  assert.throws(
    () => updateBranchResponse(JSON.stringify({ ok: true, action: "update_branch", status: "updated", head: freshHead }), 200),
    /Invalid update_branch response/,
  );
});

test("synthetic loopback RPC transport exercises positive, pending, no-op, denied, stale, contradictory, and ambiguous outcomes", async () => {
  let responder = () => ({ status: 200, body: { ok: true } });
  const seen = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      seen.push({
        method: req.method,
        url: req.url,
        originContext: req.headers["x-order-up-origin-context"],
        originProof: req.headers["x-order-up-origin-proof"],
        local: req.headers["x-order-up-local"],
        body: JSON.parse(Buffer.concat(chunks).toString("utf8")),
      });
      const reply = responder();
      res.writeHead(reply.status, { "Content-Type": reply.contentType ?? "application/json" });
      res.end(reply.raw ?? JSON.stringify(reply.body));
    });
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}`;

  async function invoke(args, { context = originContext, proof = originProof } = {}) {
    parseConversationOrigin(context, proof);
    const body = updateBranchRequest(args, undefined);
    const res = await fetch(`${baseUrl}/api/v1/rpc`, {
      method: "POST",
      headers: {
        Accept: "application/json",
        "Content-Type": "application/json",
        "X-Order-Up-Local": "1",
        "X-Order-Up-Origin-Context": context,
        "X-Order-Up-Origin-Proof": proof,
      },
      body: JSON.stringify(body),
      redirect: "error",
    });
    const raw = await res.text();
    if (!res.ok) throw new Error(`Order Up update_branch refused (HTTP ${res.status}). Recheck run_pr before retrying.`);
    return JSON.parse(updateBranchResponse(raw, res.status, body.head, body.run_id));
  }

  try {
    // Missing proof fails locally with zero HTTP requests.
    await assert.rejects(() => invoke([runId, head], { proof: "" }), /conversation binding unavailable/);
    assert.equal(seen.length, 0);

    // Positive (200 updated); arbitrary upstream secret stripped.
    responder = () => ({ status: 200, body: { ok: true, action: "update_branch", run_id: runId, status: "updated", head: freshHead, leaked: "secret-val" } });
    const pos = await invoke([runId, head]);
    assert.equal(pos.status, "updated");
    assert.equal(pos.head, freshHead);
    assert.equal(pos.leaked, undefined);
    assert.equal(seen.at(-1).originContext, originContext);
    assert.equal(seen.at(-1).originProof, originProof);
    assert.deepEqual(seen.at(-1).body, { action: "update_branch", run_id: runId, head });

    // Accepted for processing (202 pending).
    responder = () => ({ status: 202, body: { ok: true, action: "update_branch" } });
    const pending = await invoke([runId, head]);
    assert.equal(pending.status, "pending");
    assert.match(pending.message, /run_pr/);

    // 202 with explicit completion is rejected fail-closed.
    responder = () => ({ status: 202, body: { ok: true, action: "update_branch", status: "updated", head: freshHead } });
    await assert.rejects(() => invoke([runId, head]), /Invalid update_branch response/);

    // No-op (already up to date).
    responder = () => ({ status: 200, body: { ok: true, action: "update_branch", status: "up_to_date", head } });
    const noop = await invoke([runId, head]);
    assert.equal(noop.status, "up_to_date");
    assert.equal(noop.head, head);

    // Denied (unsupported controller / policy / fork / hold / pinned parent / conflict) with sanitized errors.
    for (const [status, error] of [
      [400, "Unknown inbox action: update_branch secret-a"],
      [403, "Refused: hold active or unauthorized secret-b"],
      [403, "Refused: fork PRs cannot be updated secret-c"],
      [422, "Refused: merge conflict with enrolled default base secret-d"],
    ]) {
      responder = () => ({ status, body: { error, secret: "synthetic-secret" } });
      await assert.rejects(
        () => invoke([runId, head]),
        (err) => {
          assert.match(err.message, new RegExp(`HTTP ${status}`));
          assert.ok(!err.message.includes("synthetic-secret"));
          assert.ok(!err.message.includes("secret-"));
          return true;
        },
      );
    }

    // Stale (changed head / ref moved).
    responder = () => ({ status: 409, body: { error: "Stale head", current_head: freshHead } });
    await assert.rejects(() => invoke([runId, head]), /HTTP 409/);

    // Ambiguous / empty / mismatched (503, malformed 200, {}, mismatched head).
    responder = () => ({ status: 503, body: { error: "Unknown PR state" } });
    await assert.rejects(() => invoke([runId, head]), /HTTP 503/);
    for (const reply of [
      { status: 200, raw: "", contentType: "text/plain" },
      { status: 200, body: {} },
      { status: 200, body: { ok: true, action: "update_branch", status: "updated", head } },
      { status: 200, body: { ok: true, action: "update_branch", status: "up_to_date", head: freshHead } },
    ]) {
      responder = () => reply;
      await assert.rejects(() => invoke([runId, head]), /Invalid update_branch response/);
    }
  } finally {
    server.close();
  }
});
